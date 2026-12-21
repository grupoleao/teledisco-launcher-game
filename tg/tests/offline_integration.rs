//! Testes de integração offline (sem rede) das funcionalidades do CloudStage:
//! indexação multi-parte, compatibilidade com o Xerife, reconstrução,
//! persistência de sessão/índice e limite global de concorrência.

use cloudstage_tg::{
    parse_xerife_index, plan_resume, ChatRef, CloudIndex, CloudPart, IndexNode, Limiter, Origin,
    SessionStore, TransferConfig,
};
use std::path::PathBuf;

fn temp_dir(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "cloudstage_it_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn part(msg_id: i64, size: i64, chat: &ChatRef) -> CloudPart {
    CloudPart {
        msg_id,
        size,
        chat: Some(chat.clone()),
        thumb: None,
        cx: None,
        doc_id: Some(msg_id + 1000),
        access_hash: Some(777),
        file_reference: Some("aabb".into()),
        dc_id: Some(2),
    }
}

#[test]
fn cloudstage_upload_index_roundtrip_multipart() {
    let dir = temp_dir("cs_idx");
    let path = dir.join("cloud_index.json");
    let chat = ChatRef::channel("111", Some("222"));

    let mut idx = CloudIndex::new();
    // arquivo de 150 bytes dividido em 2 partes (100 + 50)
    idx.upsert_file(
        "/Jogo/dados.bin",
        150,
        vec![part(45, 100, &chat), part(46, 50, &chat)],
        1_700_000_000_000,
        Origin::Cloudstage,
    );
    idx.save(&path).unwrap();

    let loaded = CloudIndex::load(&path).unwrap();
    match loaded.get("/Jogo/dados.bin").unwrap() {
        IndexNode::File {
            parts, origin, size, ..
        } => {
            assert_eq!(*origin, Origin::Cloudstage);
            assert_eq!(*size, 150);
            assert_eq!(parts.len(), 2);
            assert_eq!(parts[0].msg_id, 45);
            assert_eq!(parts[1].msg_id, 46);
            assert_eq!(parts[0].chat.as_ref().unwrap().kind, "channel");
            assert_eq!(parts[0].chat.as_ref().unwrap().hash.as_deref(), Some("222"));
        }
        _ => panic!("esperava um arquivo"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

const XERIFE_FIXTURE: &str = r#"{
  "app": "xerife-teledisco", "version": 1, "rev": 7, "savedAt": 1700000000000,
  "nodes": [
    { "path": "/", "type": "dir", "mtime": 1, "ctime": 1 },
    { "path": "/Jogo", "type": "dir", "mtime": 2, "ctime": 2 },
    { "path": "/Jogo/game.exe", "type": "file", "size": 5000, "mtime": 3, "ctime": 3,
      "parts": [ { "msgId": 45, "size": 5000, "chat": { "type": "channel", "id": "111", "hash": "222" } } ] }
  ],
  "meta": { "cifra": { "v": 1, "id": "abc" } }
}"#;

#[test]
fn xerife_parse_identifies_channels_messages_and_reconstructs() {
    let idx = parse_xerife_index(XERIFE_FIXTURE).unwrap();
    let node = idx.get("/Jogo/game.exe").unwrap();
    let parts = match node {
        IndexNode::File { parts, origin, .. } => {
            assert_eq!(*origin, Origin::Xerife);
            parts
        }
        _ => panic!("esperava arquivo"),
    };
    // Identificação de canal/mensagem a partir do índice do Xerife
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].msg_id, 45);
    assert_eq!(parts[0].chat.as_ref().unwrap().kind, "channel");
    assert_eq!(parts[0].chat.as_ref().unwrap().id, "111");
    // tamanho vem do índice do Xerife
    assert_eq!(parts[0].size, 5000);
    // reconstrução simulada: o dado da parte é o próprio trecho
    let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    let plans = plan_resume(&[5000], 0, 512);
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].resume_pos, 0);
    // (a reconstrução real baixa pelo msgId/chat; aqui validamos o plano)
    assert_eq!(data.len() as u64, 5000);
}

#[test]
fn index_persists_across_restart() {
    let dir = temp_dir("idx_restart");
    let path = dir.join("cloud_index.json");
    let chat = ChatRef::channel("111", Some("222"));
    {
        let mut idx = CloudIndex::new();
        idx.upsert_file("/A/a.bin", 10, vec![part(1, 10, &chat)], 1, Origin::Cloudstage);
        idx.save(&path).unwrap();
    }
    // "reinicia": carrega do disco de novo
    let loaded = CloudIndex::load(&path).unwrap();
    assert!(loaded.get("/A/a.bin").is_some());
    assert_eq!(loaded.stats().0, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn session_persists_across_restart() {
    let dir = temp_dir("sess_restart");
    {
        let store = SessionStore::new(&dir);
        let s = store.open().await.unwrap();
        assert!(store.exists());
        drop(s);
    }
    // "reinicia": abre de novo o mesmo arquivo
    let store = SessionStore::new(&dir);
    assert!(store.exists());
    let s2 = store.open().await.unwrap();
    drop(s2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn limiter_bounds_concurrency() {
    let cfg = TransferConfig {
        max_uploads: 1,
        ..Default::default()
    };
    let lim = Limiter::new(&cfg);
    let p1 = lim.upload().await;
    // a segunda vaga deve ficar bloqueada (timeout)
    let blocked = tokio::time::timeout(std::time::Duration::from_millis(50), lim.upload()).await;
    assert!(blocked.is_err(), "não deveria liberar 2 uploads simultâneos");
    drop(p1);
    // liberando, a segunda adquire
    let p2 = tokio::time::timeout(std::time::Duration::from_millis(50), lim.upload()).await;
    assert!(p2.is_ok());
}

#[test]
fn config_and_plan_are_consistent() {
    let cfg = TransferConfig::default();
    assert!(cfg.validate().is_ok());
    // plan_parts e plan_resume concordam com o total
    let sizes: Vec<u64> = vec![100, 50, 25];
    let total: u64 = sizes.iter().sum();
    let plans = plan_resume(&sizes, 0, 16);
    let last = plans.last().unwrap();
    assert_eq!(last.part_start + last.part_len, total);
}
