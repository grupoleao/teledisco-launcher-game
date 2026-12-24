//! Testes de execução (Job Object) — só Windows.
#![cfg(windows)]

use cloudstage_engine::index::INDEX_VERSION;
use cloudstage_engine::{
    cloud_saves_root, load_cache_state, plan_eviction, play, remove_game, save_cache_state,
    scan_library, set_exe_override, stage_in, user_save_label, CacheEntryState, CachePolicy, Config,
    Index, Progress,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn temp_dir(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "cloudstage_runner_test_{}_{}_{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn fake_game_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake_game"))
}

fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&p, bytes).unwrap();
}

fn make_config(lib: &Path, cache: &Path) -> Config {
    Config::new(lib.display().to_string(), cache.display().to_string())
}

fn install_game(root: &Path, ini: &str) {
    // Copia o fake_game como exe + o ini.
    fs::create_dir_all(root.join("GameA")).unwrap();
    fs::copy(fake_game_exe(), root.join("GameA").join("fake_game.exe")).unwrap();
    fs::write(root.join("GameA").join("fake_game.ini"), ini).unwrap();
}

#[test]
fn play_waits_for_grandchild_and_cwd_is_exe_folder() {
    let base = temp_dir("neto");
    let lib = base.join("lib");
    let cache = base.join("cache");
    install_game(&lib, "wait_secs: 1\nchild_wait_secs: 2\n");
    let config = make_config(&lib, &cache);
    let (index, _) = scan_library(&lib, 4, None).unwrap();
    let mut index = index;
    let cancel = Arc::new(AtomicBool::new(false));
    let mut cb = |_p: &Progress| {};
    let rep = play(&config, &mut index, "gamea", cancel, &mut cb).unwrap();
    assert!(rep.playtime_secs >= 3, "playtime={}", rep.playtime_secs);
    assert!(!rep.still_active);
    // arquivos de marca na pasta do exe (cache/GameA)
    assert!(cache.join("GameA").join("marker.txt").exists());
    assert!(cache.join("GameA").join("marker_child.txt").exists());
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn in_use_true_during_and_cleared_after() {
    let base = temp_dir("inuse");
    let lib = base.join("lib");
    let cache = base.join("cache");
    install_game(&lib, "wait_secs: 3\n");
    let config = make_config(&lib, &cache);
    let (index, _) = scan_library(&lib, 4, None).unwrap();
    let mut index = index;
    let cancel = Arc::new(AtomicBool::new(false));
    let handle = std::thread::spawn(move || {
        let mut cb = |_p: &Progress| {};
        play(&config, &mut index, "gamea", cancel, &mut cb)
    });

    // espera in_use ficar true
    let mut saw = false;
    for _ in 0..30 {
        if let Ok(st) = load_cache_state(&cache) {
            if st.entries.iter().any(|e| e.id == "gamea" && e.in_use) {
                saw = true;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(saw, "in_use não ficou true durante a execução");

    let rep = handle.join().unwrap().unwrap();
    assert!(rep.playtime_secs >= 3);
    let state = load_cache_state(&cache).unwrap();
    let e = state.entries.iter().find(|e| e.id == "gamea").unwrap();
    assert!(!e.in_use);
    assert!(cache.join("GameA").exists());
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn errors_clear_and_do_not_leave_in_use() {
    let base = temp_dir("errors");
    let lib = base.join("lib");
    let cache = base.join("cache");
    fs::create_dir_all(&lib).unwrap();
    let config = make_config(&lib, &cache);

    // id inexistente
    let mut empty = Index {
        version: INDEX_VERSION,
        library_root: lib.display().to_string(),
        scanned_at: 0,
        games: Vec::new(),
    };
    let mut cb = |_p: &Progress| {};
    let err = play(&config, &mut empty, "nope", Arc::new(AtomicBool::new(false)), &mut cb).unwrap_err();
    assert!(err.to_string().contains("não encontrado"), "{}", err);

    // sem exe
    write_file(&lib, "GameB/readme.txt", b"x");
    let (mut index, _) = scan_library(&lib, 4, None).unwrap();
    let mut cb = |_p: &Progress| {};
    let err = play(&config, &mut index, "gameb", Arc::new(AtomicBool::new(false)), &mut cb).unwrap_err();
    assert!(err.to_string().contains("sem executável"), "{}", err);

    // exe inexistente no cache (override para caminho que não existe)
    write_file(&lib, "GameC/game.exe", b"x");
    let (mut index, _) = scan_library(&lib, 4, None).unwrap();
    set_exe_override(&mut index, "gamec", Some("missing.exe")).unwrap();
    let mut cb = |_p: &Progress| {};
    let err = play(&config, &mut index, "gamec", Arc::new(AtomicBool::new(false)), &mut cb).unwrap_err();
    assert!(err.to_string().contains("não existe no cache"), "{}", err);

    // nada ficou in_use
    let state = load_cache_state(&cache).unwrap();
    assert!(state.entries.iter().all(|e| !e.in_use));
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn guard_clears_in_use_on_spawn_error() {
    let base = temp_dir("guard");
    let lib = base.join("lib");
    let cache = base.join("cache");
    // "exe" que não é um PE válido → CreateProcessW falha depois do in_use=true.
    write_file(&lib, "GameD/GameD.exe", b"isto nao e um executavel");
    let (mut index, _) = scan_library(&lib, 4, None).unwrap();
    let config = make_config(&lib, &cache);
    let mut cb = |_p: &Progress| {};
    let _ = play(&config, &mut index, "gamed", Arc::new(AtomicBool::new(false)), &mut cb).unwrap_err();
    let state = load_cache_state(&cache).unwrap();
    assert!(state.entries.iter().all(|e| !e.in_use), "in_use ficou preso");
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn play_syncs_auto_saves_and_clears_pending() {
    let base = temp_dir("saves_auto");
    let lib = base.join("lib");
    let cache = base.join("cache");
    install_game(&lib, "wait_secs: 1\n");
    let config = make_config(&lib, &cache);
    let (index, _) = scan_library(&lib, 4, None).unwrap();
    let mut index = index;
    let cancel = Arc::new(AtomicBool::new(false));
    let mut cb = |_p: &Progress| {};
    stage_in(&config, &index, "gamea", Arc::clone(&cancel), &mut cb).unwrap();
    write_file(&cache, "GameA/SaveGame/slot1.sav", b"savedata");
    let rep = play(&config, &mut index, "gamea", cancel, &mut cb).unwrap();
    assert!(rep.saves_synced);
    assert!(lib.join("GameA").join("SaveGame").join("slot1.sav").exists());
    let st = load_cache_state(&cache).unwrap();
    assert!(!st.entries.iter().find(|e| e.id == "gamea").unwrap().pending_saves);
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn none_policy_deletes_game_after_sync() {
    let base = temp_dir("saves_none");
    let lib = base.join("lib");
    let cache = base.join("cache");
    install_game(&lib, "wait_secs: 1\n");
    let mut config = make_config(&lib, &cache);
    config.cache_policy = CachePolicy::None;
    let (index, _) = scan_library(&lib, 4, None).unwrap();
    let mut index = index;
    let cancel = Arc::new(AtomicBool::new(false));
    let mut cb = |_p: &Progress| {};
    let rep = play(&config, &mut index, "gamea", cancel, &mut cb).unwrap();
    assert!(rep.saves_synced);
    assert!(!cache.join("GameA").exists(), "jogo deveria ter sido apagado (none)");
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn play_with_pending_syncs_before_stage() {
    let base = temp_dir("saves_pending");
    let lib = base.join("lib");
    let cache = base.join("cache");
    install_game(&lib, "wait_secs: 1\n");
    let config = make_config(&lib, &cache);
    let (index, _) = scan_library(&lib, 4, None).unwrap();
    let mut index = index;
    let cancel = Arc::new(AtomicBool::new(false));
    let mut cb = |_p: &Progress| {};
    stage_in(&config, &index, "gamea", Arc::clone(&cancel), &mut cb).unwrap();
    write_file(&cache, "GameA/SaveGame/slot1.sav", b"savedata");
    let mut st = load_cache_state(&cache).unwrap();
    st.entries.iter_mut().find(|e| e.id == "gamea").unwrap().pending_saves = true;
    save_cache_state(&cache, &st).unwrap();
    let rep = play(&config, &mut index, "gamea", cancel, &mut cb).unwrap();
    assert!(rep.saves_synced);
    assert!(lib.join("GameA").join("SaveGame").join("slot1.sav").exists());
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn user_save_backup_and_restore() {
    let base = temp_dir("saves_user");
    let lib = base.join("lib");
    let cache = base.join("cache");
    install_game(&lib, "wait_secs: 1\n");
    let external = base.join("external_saves");
    write_file(&external, "slot.dat", b"user-save");
    let config = make_config(&lib, &cache);
    let (mut index, _) = scan_library(&lib, 4, None).unwrap();
    if let Some(g) = index.games.iter_mut().find(|g| g.id == "gamea") {
        g.save_paths = vec![external.display().to_string()];
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let mut cb = |_p: &Progress| {};
    let rep = play(&config, &mut index, "gamea", cancel, &mut cb).unwrap();
    assert!(rep.saves_synced);
    let label = user_save_label(&external);
    assert!(cloud_saves_root(&lib).join("GameA").join(label).join("slot.dat").exists());

    fs::remove_dir_all(&external).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut cb = |_p: &Progress| {};
    let _ = play(&config, &mut index, "gamea", cancel, &mut cb).unwrap();
    assert!(external.join("slot.dat").exists(), "save do usuário não foi restaurado");
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn oversize_game_runs_and_is_deleted_after_sync() {
    let base = temp_dir("oversize_run");
    let lib = base.join("lib");
    let cache = base.join("cache");
    install_game(&lib, "wait_secs: 1\n");
    let mut config = make_config(&lib, &cache);
    config.cache_policy = CachePolicy::LimitGb { gb: 1 };
    let (mut index, _) = scan_library(&lib, 4, None).unwrap();
    // O índice diz que o jogo passa do teto de 1 GB.
    if let Some(g) = index.games.iter_mut().find(|g| g.id == "gamea") {
        g.size_bytes = 1024 * 1024 * 1024 + 1;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let mut cb = |_p: &Progress| {};
    let rep = play(&config, &mut index, "gamea", cancel, &mut cb).unwrap();
    assert!(rep.saves_synced);
    assert!(
        rep.temporary_removed,
        "cópia temporária deveria ser apagada depois do envio"
    );
    assert!(
        !cache.join("GameA").exists(),
        "jogo maior que o teto deve sair do SSD ao fechar"
    );
    assert!(
        lib.join("GameA").join("marker.txt").exists(),
        "alterações feitas pelo jogo deveriam ter sido enviadas"
    );
    let st = load_cache_state(&cache).unwrap();
    assert!(st.entries.iter().all(|e| e.id != "gamea"));
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn play_keeps_handed_off_state_and_protection() {
    let base = temp_dir("handed_play");
    let lib = base.join("lib");
    let cache = base.join("cache");
    install_game(&lib, "wait_secs: 1\n");
    let config = make_config(&lib, &cache);
    let (mut index, _) = scan_library(&lib, 4, None).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let mut cb = |_p: &Progress| {};
    stage_in(&config, &index, "gamea", Arc::clone(&cancel), &mut cb).unwrap();

    // Simula o envio verificado: entrada handed_off aguardando confirmação.
    let mut st = load_cache_state(&cache).unwrap();
    st.entries
        .iter_mut()
        .find(|e| e.id == "gamea")
        .unwrap()
        .state = CacheEntryState::HandedOff;
    save_cache_state(&cache, &st).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let mut cb = |_p: &Progress| {};
    let rep = play(&config, &mut index, "gamea", cancel, &mut cb).unwrap();
    assert!(rep.saves_synced);

    // Abrir o jogo (stage_in + play) não tira a entrada do handed_off.
    let after = load_cache_state(&cache).unwrap();
    let entry = after.entries.iter().find(|e| e.id == "gamea").unwrap();
    assert_eq!(
        entry.state,
        CacheEntryState::HandedOff,
        "play não pode tirar a entrada do handed_off"
    );
    assert!(!entry.in_use);
    assert!(!entry.pending_saves);

    // Continua protegida: fora do plan_eviction e remover exige confirmação (force).
    let evict = plan_eviction(&after, &CachePolicy::None, 0, &[], 0).unwrap();
    assert!(
        !evict.contains(&"gamea".to_string()),
        "handed_off não pode entrar no plan_eviction: {:?}",
        evict
    );
    assert!(remove_game(&config, "gamea", false).is_err());
    fs::remove_dir_all(&base).unwrap();
}
