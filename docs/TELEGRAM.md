# Telegram próprio do CloudStage (crate `tg/`)

Este documento descreve o subsistema de Telegram do CloudStage Launcher: um cliente
MTProto próprio, independente do Xerife, que permite autenticar, indexar e (via
`BlockingTelegramClient`) baixar/enviar arquivos diretamente do Telegram.

> **Estado:** o crate `tg/` está implementado e coberto por testes **offline**
> (planejamento, indexação, reconstrução simulada, persistência, concorrência).
> O teste **real** contra o Telegram (rede + credenciais + login) ainda está
> **pendente** — veja "Como executar e testar" e "Limitações".

## 1. Arquitetura do sistema

```
teledisco-launcher-game/
├─ engine/   cloudstage-engine (Rust, std + serde + windows-sys) — launcher: cópia, cache, saves, runner
├─ app/      Tauri v2 (frontend HTML/JS + comandos Rust)
└─ tg/       cloudstage-tg (Rust + grammers + tokio) — Telegram próprio
   ├─ src/
   │  ├─ error.rs        erros + classificação (FLOOD_WAIT, sessão revogada)
   │  ├─ vault.rs        DPAPI (Windows) para segredos
   │  ├─ credentials.rs  api_id/api_hash (nunca em log)
   │  ├─ session.rs      sessão SQLite própria
   │  ├─ client.rs       TelegramClient (async) + BlockingTelegramClient (sync)
   │  ├─ auth.rs         fluxo de login / recuperação
   │  ├─ media.rs        ChatRef, DocumentInfo, extração de documentos
   │  ├─ index.rs        índice próprio (arquivo → partes/mensagens)
   │  ├─ xerife.rs       leitura do índice do Xerife (somente leitura)
   │  ├─ transfer.rs     TransferConfig + Limiter (concorrência global)
   │  ├─ upload.rs       motor de upload
   │  └─ download.rs     motor de download
   ├─ examples/auth.rs   login interativo (validação manual)
   └─ tests/offline_integration.rs   testes de integração offline
```

O `tg/` **não depende** do Xerife nem da unidade `T:`; fala MTProto direto pelo
grammers. O `engine/` e o `app/` **não foram alterados**: o launcher continua
funcionando como antes (upload/download atuais via `T:` preservados). A fiação do
`tg/` no stage in/out do engine é o próximo passo.

## 2. Bibliotecas utilizadas

| Crate | Uso |
|---|---|
| `grammers-client` 0.12 | Cliente MTProto de alto nível (auth, canais, mensagens, upload/download, `iter_download`) |
| `grammers-session` 0.12 (`sqlite-storage`) | Storage de sessão SQLite (`SqliteSession`) |
| `tokio` 1 (`rt-multi-thread`, `macros`, `time`, `sync`, `fs`) | Runtime assíncrono, semáforos e I/O de arquivo |
| `serde` / `serde_json` | Persistência de índice e credenciais |
| `windows-sys` 0.48 (`Win32_Security_Cryptography`, `Win32_System_Memory`, `Win32_Foundation`) | DPAPI (`CryptProtectData`/`CryptUnprotectData`) |

Alvo de build: `x86_64-pc-windows-gnu` com linker MinGW (`tg/.cargo/config.toml`).

## 3. Autenticação

Fluxo em `client.rs` + `auth.rs`, espelhando o Telegram Desktop:

1. **Credenciais do app**: `api_id` e `api_hash` próprios do CloudStage (registrados
   em my.telegram.org). Carregados de `CLOUDSTAGE_API_ID`/`CLOUDSTAGE_API_HASH` ou de
   `telegram.json` no diretório de dados. **Nunca** são do Xerife.
2. **Login por telefone + código**:
   - `send_code(phone)` → pede o código;
   - `sign_in(token, code)` → `SignInOutcome::Done` ou `PasswordRequired`;
   - `check_password(password_token, senha)` se houver 2FA.
3. **Validação de sessão**: `validate_session()` chama `updates.GetState` (barato);
   distingue sessão **revogada** (`AUTH_KEY_UNREGISTERED`, `SESSION_REVOKED`,
   `SESSION_EXPIRED`, `USER_DEACTIVATED`, ...) de erro de rede.
4. `get_me()` devolve `UserInfo` (id/nome/username/telefone).
5. `sign_out()` encerra a sessão.

`auth::recover(&client)` resume o estado ao abrir: `Valid` (logado) ou `Revoked`
(precisa logar de novo).

## 4. Gerenciamento de sessão e credenciais

- **Sessão**: `SessionStore` usa `SqliteSession` num arquivo `telegram.session` no
  diretório de dados **privado do usuário**. Reabrir o mesmo arquivo recupera o login
  sem reautenticar (enquanto o Telegram não revogar).
- **Credenciais**: `Credentials` tem `Debug` **customizado** que redige o `api_hash`
  (`<oculto>`), para nunca vazar em log/debug. `save_credentials(dir, creds, encrypt)`
  grava `telegram.json`; com `encrypt=true` (Windows) o `api_hash` é cifrado com
  **DPAPI** (`api_hash_enc`), sem ficar em texto.
- **Segredos em repouso**: `vault::seal`/`open` usam DPAPI (amarrado ao usuário desta
  máquina).

## 5. Upload (`upload.rs`)

`upload_file(client, path, peer, chat, cfg, limiter, cancel) -> Vec<CloudPart>`:

1. Lê o tamanho do arquivo; recusa arquivo vazio.
2. Divide em partes com `plan_parts(size, cfg.part_size)` (padrão 1900 MiB, abaixo do
   limite oficial de 2 GB por arquivo). Nome das partes: `<nome>.parteNNN`.
3. Para cada parte: abre o arquivo, faz `seek` até o offset e lê só a faixa com
   `tokio::io::Take` (**streaming**, sem carregar o arquivo inteiro na memória).
4. `upload_stream(&mut take, len, nome)` (o grammers usa blocos de 512 KB — limite
   oficial do `SaveFilePart`) e `send_message(peer, InputMessage::file(uploaded))`
   (envia como documento, preservando o nome).
5. Extrai os identificadores reais da mensagem enviada (`media::document_info`) e
   devolve `CloudPart` (`msg_id`, `size`, `chat`, `doc_id`, `access_hash`,
   `file_reference`, `dc_id`) — prontos para o índice.

A mensagem vira a "parte" no índice (`CloudIndex`), então o arquivo pode ser
identificado e baixado depois sem novo upload.

## 6. Download (`download.rs`)

`download_file(client, parts, dest, cfg, limiter, cancel) -> DownloadReport`:

1. Soma o `size` das partes = total esperado.
2. Abre `dest` (cria se não existir); considera o tamanho atual para **retomar**.
3. `plan_resume` decide, **por parte**, o que baixar: pula partes inteiras já feitas e,
   na parte corrente, alinha o `skip_chunks` **dentro da parte** (evita corrupção em
   multi-parte cujo tamanho não é múltiplo do bloco).
4. Para cada parte pendente: `fetch_message` (busca a mensagem por `msg_id` + `chat`
   para obter o `file_reference` atualizado), `iter_download(&media).chunk_size(...)`,
   opcionalmente `skip_chunks(...)`, e escreve os blocos sequencialmente no arquivo.
5. Cancela cooperativamente (`AtomicBool`).
6. **Integridade**: verifica que o arquivo final tem exatamente o total esperado.

### Capacidades atendidas
- Pequenos e grandes (blocos de até 512 KB; multi-parte para >1,9 GB).
- Arquivos do CloudStage e do Xerife (ambos usam `CloudPart`; a origem não importa).
- Reconstrução multi-parte (soma cumulativa dos `size`).
- Retomada de download (tamanho existente + `skip_chunks`; ver `plan_resume`).
- Integridade por tamanho (hash por conteúdo é melhoria futura).

## 7. Indexação (`index.rs`)

- Formato próprio em `cloud_index.json` (`app: "cloudstage"`): lista de nós
  `Dir`/`File`; cada `File` tem `size`, `mtime`, `parts: Vec<CloudPart>` e `origin`
  (`cloudstage` | `xerife`).
- `CloudPart` guarda `msg_id`, `size`, `chat` (tipo/id/hash), e opcionalmente
  `doc_id`, `access_hash`, `file_reference`, `dc_id`, `thumb` e `cx` (IV de
  criptografia do Xerife).
- **Persistência atômica** (`cloud_index.json.tmp` → rename) e recarga no reinício.
- **Incremental**: cursor por canal (`last_id` em `meta.channels`) e
  `known_message_ids()`/`has_message` para pular o que já foi indexado.
- `apply_document(root, doc, origin)` transforma um `DocumentInfo` (documento de uma
  mensagem) em arquivo na árvore, marcando a origem.
- Nomes seguros para Windows (`sanitize_name`), caminhos normalizados
  (`normalize_path`, comparação sem caixa).

## 8. Compatibilidade com arquivos do Xerife (`xerife.rs`)

- `parse_xerife_index(json)` lê o formato do Xerife (`teledisco-indice.json`) **em modo
  somente leitura** e converte para `CloudIndex` com `origin = xerife`, preservando
  `msgId`, `size`, `chat` (`type`/`id`/`hash`), `thumb`, `cx` e o cofre `meta.cifra`.
- O CloudStage localiza as mensagens pelo `msg_id` + `chat` (para baixar via
  `fetch_message`); os identificadores de download são reobtidos da mensagem real.
- **Nada do Xerife é modificado**; o Xerife continua funcionando de forma independente
  (sessões próprias).

## 9. Concorrência (`transfer.rs`)

- `Limiter` = três semáforos globais (`tokio::sync::Semaphore`):
  `requests` (teto global de requisições), `uploads` (arquivos em upload simultâneo) e
  `downloads` (arquivos em download simultâneo).
- O `download_file` adquire uma vaga de download e, a cada bloco, uma vaga de
  requisição. O `upload_file` adquire uma vaga de upload.
- O `BlockingTelegramClient` compartilha um único `Limiter`/`TransferConfig`, de modo
  que o limite é global entre transferências (não por download isolado).

## 10. Configurações de desempenho (`TransferConfig`)

| Campo | Padrão | Observação |
|---|---|---|
| `part_size` | 1900 MiB | abaixo do limite oficial de 2 GB por arquivo |
| `upload_chunk_size` | 512 KB | limite oficial do `SaveFilePart` |
| `download_chunk_size` | 512 KB | alinhado a múltiplo de 4 KiB e 4 KiB..512 KiB |
| `max_uploads` | 2 | arquivos em upload simultâneo |
| `max_downloads` | 3 | arquivos em download simultâneo |
| `max_concurrent_requests` | 8 | teto global de requisições |
| `retries` | 5 | tentativas por bloco |
| `flood_wait_cap_secs` | 60 | teto de espera em `FLOOD_WAIT` |

`validate()`/`sanitized()` ajustam para faixas seguras. Os valores **não** são
apresentados como limites oficiais do Telegram; os únicos limites oficiais refletidos
são 512 KB por `SaveFilePart` e 2 GB por arquivo.

## 11. Tratamento de erros

- Enum `Error`: `Credentials`, `Auth`, `Session`, `Io`, `Json`, `NotAuthorized`,
  `FloodWait { seconds }`, `RateLimited`, `Network`, `NotSupported`, `Invalid`.
- Helpers puros: `is_auth_revoked(msg)`, `flood_wait_seconds(msg)`,
  `classify_invocation(msg)` (converte mensagem do grammers em `Error`).
- `FLOOD_WAIT` e migração de DC/refresh de `file_reference` são tratados também pelo
  próprio grammers (`iter_download`/`upload_stream`); o nosso código classifica e
  expõe `flood_wait_cap_secs`.
- Cancelamento cooperativo por `AtomicBool` em download e upload.
- Erros por arquivo não derrubam o processo (retornam `Result`); nada de `unwrap()` em
  caminho de disco/rede/usuário.

## 12. Como executar e testar

**Compilar e testar (offline, sem rede):**
```powershell
cd C:\Programacao\GitHub\teledisco-launcher-game\tg
cargo build
cargo test
```
Saída esperada: **33 testes unitários + 6 de integração offline** passando.

**Login real (validação manual — exige credenciais próprias do CloudStage):**
```powershell
cd C:\Programacao\GitHub\teledisco-launcher-game\tg
$env:CLOUDSTAGE_API_ID  = "<seu api_id>"
$env:CLOUDSTAGE_API_HASH = "<seu api_hash>"
cargo run --example auth
```
O exemplo recupera a sessão (`telegram.session`) ou conduz login (telefone → código →
senha 2FA) e imprime o usuário autenticado.

**Uso programático (síncrono, pelo `BlockingTelegramClient`):**
```rust
let creds = loading_credentials...; // vindo de credentials::load_credentials(dir)
let tg = BlockingTelegramClient::connect(&creds, &data_dir)?;
if !tg.is_authorized()? { /* fluxo de login */ }
// baixar um arquivo a partir das partes do índice (com retomada/integridade):
tg.download_file(&parts, &dest_path, &cancel)?;
// enviar arquivo e receber as partes para o índice:
let parts = tg.upload_file(&file_path, &input_peer, &chat_ref, &cancel)?;
```
Funções assíncronas equivalentes: `cloudstage_tg::download_file` e
`cloudstage_tg::upload_file`; o índice é `CloudIndex`.

## 13. Limitações conhecidas

- **Validação real pendente**: os testes de rede (upload/download reais, `FLOOD_WAIT`
  real, memória/CPU reais, integração real com o Xerife) exigem conta do Telegram +
  credenciais + login; não foram executados aqui.
- **Xerife — canal principal**: partes do Xerife no canal principal têm `chat` nulo no
  índice; o download precisa do `chat` para resolver o peer. Canales-pasta do Xerife
  (com `chat`) funcionam.
- **Retomada de upload no meio de uma parte**: o Telegram não permite retomar um
  `SaveFilePart` falho de forma limpa; em falha o arquivo é reenviado do início.
- **Índice em Vec**: `upsert_file` faz busca linear; indexar milhares de arquivos é
  O(N²) (verificação de mensagem já foi otimizada para não alocar por documento).
- **Integridade**: comparação por tamanho; hash por conteúdo é melhoria futura.
- **Integração no engine/app**: `tg/` ainda não está ligado ao stage in/out do engine
  (o launcher continua usando `T:`); a fachada bloqueante já existe para essa fiação.


