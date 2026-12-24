use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use cloudstage_engine::{
    copy_tree, enforce_policy, free_space_bytes, history_path, list_orphans, load_cache_state,
    load_config, load_index, play, record_copy, remove_game, save_config, save_index, scan_library,
    set_exe_override, stage_in, sync_all_saves, unix_now, validate_config, validate_user_save_path,
    CacheEntryState, CachePolicy, Config, CopyKind, CopyRecord, Options, Progress, Report,
    DEFAULT_MTIME_TOLERANCE_SECS, DEFAULT_THREADS, MAX_THREADS, MIN_THREADS,
};

enum Cmd {
    Copy {
        src: PathBuf,
        dst: PathBuf,
        threads: usize,
        buffer_bytes: usize,
    },
    Bench {
        src: PathBuf,
        tmp: PathBuf,
        threads: Vec<usize>,
        buffer_bytes: usize,
    },
    Scan {
        library: PathBuf,
        index: PathBuf,
        threads: usize,
    },
    List {
        index: PathBuf,
    },
    SetExe {
        id: String,
        exe: String,
        index: PathBuf,
    },
    ConfigInit {
        library: PathBuf,
        cache: PathBuf,
        config: PathBuf,
    },
    ConfigSetPolicy {
        policy: CachePolicy,
        config: PathBuf,
    },
    ConfigShow {
        config: PathBuf,
    },
    Stage {
        id: String,
        index: PathBuf,
        config: PathBuf,
    },
    CacheStatus {
        config: PathBuf,
    },
    CacheRemove {
        id: String,
        force: bool,
        config: PathBuf,
    },
    CacheEnforce {
        config: PathBuf,
    },
    Play {
        id: String,
        index: PathBuf,
        config: PathBuf,
    },
    SavesAdd {
        id: String,
        path: String,
        index: PathBuf,
    },
    SavesList {
        id: String,
        index: PathBuf,
    },
    SavesRemove {
        id: String,
        path: String,
        index: PathBuf,
    },
    SavesSync {
        id: String,
        index: PathBuf,
        config: PathBuf,
    },
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match parse(&args) {
        Ok(Cmd::Copy {
            src,
            dst,
            threads,
            buffer_bytes,
        }) => cmd_copy(&src, &dst, threads, buffer_bytes),
        Ok(Cmd::Bench {
            src,
            tmp,
            threads,
            buffer_bytes,
        }) => cmd_bench(&src, &tmp, &threads, buffer_bytes),
        Ok(Cmd::Scan {
            library,
            index,
            threads,
        }) => cmd_scan(&library, &index, threads),
        Ok(Cmd::List { index }) => cmd_list(&index),
        Ok(Cmd::SetExe { id, exe, index }) => cmd_set_exe(&id, &exe, &index),
        Ok(Cmd::ConfigInit {
            library,
            cache,
            config,
        }) => cmd_config_init(&library, &cache, &config),
        Ok(Cmd::ConfigSetPolicy { policy, config }) => cmd_config_set_policy(&policy, &config),
        Ok(Cmd::ConfigShow { config }) => cmd_config_show(&config),
        Ok(Cmd::Stage {
            id,
            index,
            config,
        }) => cmd_stage(&id, &index, &config),
        Ok(Cmd::CacheStatus { config }) => cmd_cache_status(&config),
        Ok(Cmd::CacheRemove { id, force, config }) => cmd_cache_remove(&id, force, &config),
        Ok(Cmd::CacheEnforce { config }) => cmd_cache_enforce(&config),
        Ok(Cmd::Play {
            id,
            index,
            config,
        }) => cmd_play(&id, &index, &config),
        Ok(Cmd::SavesAdd { id, path, index }) => cmd_saves_add(&id, &path, &index),
        Ok(Cmd::SavesList { id, index }) => cmd_saves_list(&id, &index),
        Ok(Cmd::SavesRemove { id, path, index }) => cmd_saves_remove(&id, &path, &index),
        Ok(Cmd::SavesSync { id, index, config }) => cmd_saves_sync(&id, &index, &config),
        Err(e) => {
            eprintln!("erro: {}", e);
            print_usage();
            process::exit(2);
        }
    }
}

fn parse(args: &[String]) -> Result<Cmd, String> {
    if args.is_empty() {
        return Err("nenhum comando informado".to_string());
    }
    match args[0].as_str() {
        "copy" => parse_copy(&args[1..]),
        "bench" => parse_bench(&args[1..]),
        "scan" => parse_scan(&args[1..]),
        "list" => parse_list(&args[1..]),
        "set-exe" => parse_set_exe(&args[1..]),
        "config" => parse_config(&args[1..]),
        "stage" => parse_stage(&args[1..]),
        "cache" => parse_cache(&args[1..]),
        "play" => parse_play(&args[1..]),
        "saves" => parse_saves(&args[1..]),
        other => Err(format!("comando desconhecido: {}", other)),
    }
}

fn parse_copy(args: &[String]) -> Result<Cmd, String> {
    let mut src = None;
    let mut dst = None;
    let mut threads = DEFAULT_THREADS;
    let mut buffer_mb = 4usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--threads" => {
                i += 1;
                threads = parse_usize(args.get(i), "--threads")?;
            }
            "--buffer-mb" => {
                i += 1;
                buffer_mb = parse_usize(args.get(i), "--buffer-mb")?;
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if src.is_none() {
                    src = Some(PathBuf::from(other));
                } else if dst.is_none() {
                    dst = Some(PathBuf::from(other));
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let src = src.ok_or("origem ausente")?;
    let dst = dst.ok_or("destino ausente")?;
    validate_threads(threads)?;
    let buffer_bytes = buffer_mb
        .checked_mul(1024 * 1024)
        .ok_or("valor de --buffer-mb muito grande")?;
    Ok(Cmd::Copy {
        src,
        dst,
        threads,
        buffer_bytes,
    })
}
fn parse_bench(args: &[String]) -> Result<Cmd, String> {
    let mut src = None;
    let mut tmp = None;
    let mut threads = vec![1, 4, 8, 16];
    let mut buffer_mb = 4usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--threads" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "--threads precisa de um valor".to_string())?;
                threads = parse_thread_list(raw)?;
            }
            "--buffer-mb" => {
                i += 1;
                buffer_mb = parse_usize(args.get(i), "--buffer-mb")?;
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if src.is_none() {
                    src = Some(PathBuf::from(other));
                } else if tmp.is_none() {
                    tmp = Some(PathBuf::from(other));
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let src = src.ok_or("origem ausente")?;
    let tmp = tmp.ok_or("pasta temporária ausente")?;
    let buffer_bytes = buffer_mb
        .checked_mul(1024 * 1024)
        .ok_or("valor de --buffer-mb muito grande")?;
    Ok(Cmd::Bench {
        src,
        tmp,
        threads,
        buffer_bytes,
    })
}

fn parse_scan(args: &[String]) -> Result<Cmd, String> {
    let mut library = None;
    let mut index = PathBuf::from("library_index.json");
    let mut threads = DEFAULT_THREADS;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" => {
                i += 1;
                index = PathBuf::from(args.get(i).ok_or("--index precisa de um valor")?);
            }
            "--threads" => {
                i += 1;
                threads = parse_usize(args.get(i), "--threads")?;
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if library.is_none() {
                    library = Some(PathBuf::from(other));
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let library = library.ok_or("biblioteca ausente")?;
    validate_threads(threads)?;
    Ok(Cmd::Scan {
        library,
        index,
        threads,
    })
}

fn parse_list(args: &[String]) -> Result<Cmd, String> {
    let mut index = PathBuf::from("library_index.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" => {
                i += 1;
                index = PathBuf::from(args.get(i).ok_or("--index precisa de um valor")?);
            }
            other => return Err(format!("argumento inesperado: {}", other)),
        }
        i += 1;
    }
    Ok(Cmd::List { index })
}

fn parse_set_exe(args: &[String]) -> Result<Cmd, String> {
    let mut id = None;
    let mut exe = None;
    let mut index = PathBuf::from("library_index.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" => {
                i += 1;
                index = PathBuf::from(args.get(i).ok_or("--index precisa de um valor")?);
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if id.is_none() {
                    id = Some(other.to_string());
                } else if exe.is_none() {
                    exe = Some(other.to_string());
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let id = id.ok_or("id do jogo ausente")?;
    let exe = exe.ok_or("caminho do exe ausente")?;
    Ok(Cmd::SetExe { id, exe, index })
}

fn parse_config(args: &[String]) -> Result<Cmd, String> {
    if args.is_empty() {
        return Err("subcomando de config ausente (init, set-policy ou show)".to_string());
    }
    match args[0].as_str() {
        "init" => parse_config_init(&args[1..]),
        "set-policy" => parse_config_set_policy(&args[1..]),
        "show" => parse_config_show(&args[1..]),
        other => Err(format!("subcomando de config desconhecido: {}", other)),
    }
}

fn parse_config_init(args: &[String]) -> Result<Cmd, String> {
    let mut library = None;
    let mut cache = None;
    let mut config = PathBuf::from("config.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--library" => {
                i += 1;
                library = Some(PathBuf::from(args.get(i).ok_or("--library precisa de um valor")?));
            }
            "--cache" => {
                i += 1;
                cache = Some(PathBuf::from(args.get(i).ok_or("--cache precisa de um valor")?));
            }
            "--config" => {
                i += 1;
                config = PathBuf::from(args.get(i).ok_or("--config precisa de um valor")?);
            }
            other => return Err(format!("argumento inesperado: {}", other)),
        }
        i += 1;
    }
    let library = library.ok_or("--library é obrigatório")?;
    let cache = cache.ok_or("--cache é obrigatório")?;
    Ok(Cmd::ConfigInit {
        library,
        cache,
        config,
    })
}

fn parse_config_set_policy(args: &[String]) -> Result<Cmd, String> {
    let mut config = PathBuf::from("config.json");
    let mut mode: Option<String> = None;
    let mut value: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                config = PathBuf::from(args.get(i).ok_or("--config precisa de um valor")?);
            }
            "none" | "keep-last" | "limit-gb" => mode = Some(args[i].clone()),
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if value.is_none() {
                    value = Some(other.to_string());
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let mode = mode.ok_or("modo de política ausente (none, keep-last ou limit-gb)")?;
    let policy = match mode.as_str() {
        "none" => CachePolicy::None,
        "keep-last" => {
            let n: usize = value
                .ok_or("keep-last precisa de um N")?
                .parse()
                .map_err(|_| "valor inválido para keep-last".to_string())?;
            CachePolicy::KeepLast { count: n }
        }
        "limit-gb" => {
            let gb: u64 = value
                .ok_or("limit-gb precisa de um GB")?
                .parse()
                .map_err(|_| "valor inválido para limit-gb".to_string())?;
            CachePolicy::LimitGb { gb }
        }
        _ => unreachable!(),
    };
    Ok(Cmd::ConfigSetPolicy { policy, config })
}

fn parse_config_show(args: &[String]) -> Result<Cmd, String> {
    let mut config = PathBuf::from("config.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                config = PathBuf::from(args.get(i).ok_or("--config precisa de um valor")?);
            }
            other => return Err(format!("argumento inesperado: {}", other)),
        }
        i += 1;
    }
    Ok(Cmd::ConfigShow { config })
}
fn parse_stage(args: &[String]) -> Result<Cmd, String> {
    let mut id = None;
    let mut index = PathBuf::from("library_index.json");
    let mut config = PathBuf::from("config.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" => {
                i += 1;
                index = PathBuf::from(args.get(i).ok_or("--index precisa de um valor")?);
            }
            "--config" => {
                i += 1;
                config = PathBuf::from(args.get(i).ok_or("--config precisa de um valor")?);
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if id.is_none() {
                    id = Some(other.to_string());
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let id = id.ok_or("id do jogo ausente")?;
    Ok(Cmd::Stage { id, index, config })
}

fn parse_play(args: &[String]) -> Result<Cmd, String> {
    let mut id = None;
    let mut index = PathBuf::from("library_index.json");
    let mut config = PathBuf::from("config.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" => {
                i += 1;
                index = PathBuf::from(args.get(i).ok_or("--index precisa de um valor")?);
            }
            "--config" => {
                i += 1;
                config = PathBuf::from(args.get(i).ok_or("--config precisa de um valor")?);
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if id.is_none() {
                    id = Some(other.to_string());
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let id = id.ok_or("id do jogo ausente")?;
    Ok(Cmd::Play { id, index, config })
}

fn parse_saves(args: &[String]) -> Result<Cmd, String> {
    if args.is_empty() {
        return Err("subcomando de saves ausente (add, list, remove ou sync)".to_string());
    }
    match args[0].as_str() {
        "add" => parse_saves_add(&args[1..]),
        "list" => parse_saves_list(&args[1..]),
        "remove" => parse_saves_remove(&args[1..]),
        "sync" => parse_saves_sync(&args[1..]),
        other => Err(format!("subcomando de saves desconhecido: {}", other)),
    }
}

fn parse_saves_add(args: &[String]) -> Result<Cmd, String> {
    let mut id = None;
    let mut path = None;
    let mut index = PathBuf::from("library_index.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" => {
                i += 1;
                index = PathBuf::from(args.get(i).ok_or("--index precisa de um valor")?);
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if id.is_none() {
                    id = Some(other.to_string());
                } else if path.is_none() {
                    path = Some(other.to_string());
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let id = id.ok_or("id do jogo ausente")?;
    let path = path.ok_or("caminho do save ausente")?;
    Ok(Cmd::SavesAdd { id, path, index })
}

fn parse_saves_list(args: &[String]) -> Result<Cmd, String> {
    let mut id = None;
    let mut index = PathBuf::from("library_index.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" => {
                i += 1;
                index = PathBuf::from(args.get(i).ok_or("--index precisa de um valor")?);
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if id.is_none() {
                    id = Some(other.to_string());
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let id = id.ok_or("id do jogo ausente")?;
    Ok(Cmd::SavesList { id, index })
}

fn parse_saves_remove(args: &[String]) -> Result<Cmd, String> {
    let mut id = None;
    let mut path = None;
    let mut index = PathBuf::from("library_index.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" => {
                i += 1;
                index = PathBuf::from(args.get(i).ok_or("--index precisa de um valor")?);
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if id.is_none() {
                    id = Some(other.to_string());
                } else if path.is_none() {
                    path = Some(other.to_string());
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let id = id.ok_or("id do jogo ausente")?;
    let path = path.ok_or("caminho do save ausente")?;
    Ok(Cmd::SavesRemove { id, path, index })
}

fn parse_saves_sync(args: &[String]) -> Result<Cmd, String> {
    let mut id = None;
    let mut index = PathBuf::from("library_index.json");
    let mut config = PathBuf::from("config.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" => {
                i += 1;
                index = PathBuf::from(args.get(i).ok_or("--index precisa de um valor")?);
            }
            "--config" => {
                i += 1;
                config = PathBuf::from(args.get(i).ok_or("--config precisa de um valor")?);
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if id.is_none() {
                    id = Some(other.to_string());
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let id = id.ok_or("id do jogo ausente")?;
    Ok(Cmd::SavesSync { id, index, config })
}

fn parse_cache(args: &[String]) -> Result<Cmd, String> {
    if args.is_empty() {
        return Err("subcomando de cache ausente (status, remove ou enforce)".to_string());
    }
    match args[0].as_str() {
        "status" => parse_cache_status(&args[1..]),
        "remove" => parse_cache_remove(&args[1..]),
        "enforce" => parse_cache_enforce(&args[1..]),
        other => Err(format!("subcomando de cache desconhecido: {}", other)),
    }
}

fn parse_cache_status(args: &[String]) -> Result<Cmd, String> {
    let mut config = PathBuf::from("config.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                config = PathBuf::from(args.get(i).ok_or("--config precisa de um valor")?);
            }
            other => return Err(format!("argumento inesperado: {}", other)),
        }
        i += 1;
    }
    Ok(Cmd::CacheStatus { config })
}

fn parse_cache_remove(args: &[String]) -> Result<Cmd, String> {
    let mut id = None;
    let mut force = false;
    let mut config = PathBuf::from("config.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--force" => force = true,
            "--config" => {
                i += 1;
                config = PathBuf::from(args.get(i).ok_or("--config precisa de um valor")?);
            }
            other => {
                if other.starts_with("--") {
                    return Err(format!("flag desconhecida: {}", other));
                }
                if id.is_none() {
                    id = Some(other.to_string());
                } else {
                    return Err(format!("argumento extra: {}", other));
                }
            }
        }
        i += 1;
    }
    let id = id.ok_or("id do jogo ausente")?;
    Ok(Cmd::CacheRemove { id, force, config })
}

fn parse_cache_enforce(args: &[String]) -> Result<Cmd, String> {
    let mut config = PathBuf::from("config.json");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                config = PathBuf::from(args.get(i).ok_or("--config precisa de um valor")?);
            }
            other => return Err(format!("argumento inesperado: {}", other)),
        }
        i += 1;
    }
    Ok(Cmd::CacheEnforce { config })
}

fn parse_thread_list(raw: &str) -> Result<Vec<usize>, String> {

    let mut out = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err("lista de threads vazia ou com vírgula sobrando".to_string());
        }
        let n: usize = part
            .parse()
            .map_err(|_| format!("valor inválido de thread: {}", part))?;
        validate_threads(n)?;
        out.push(n);
    }
    if out.is_empty() {
        return Err("lista de threads vazia".to_string());
    }
    Ok(out)
}

fn parse_usize(v: Option<&String>, flag: &str) -> Result<usize, String> {
    let v = v.ok_or_else(|| format!("{} precisa de um valor", flag))?;
    v.parse::<usize>()
        .map_err(|_| format!("valor inválido para {}: {}", flag, v))
}

fn validate_threads(n: usize) -> Result<(), String> {
    if n < MIN_THREADS || n > MAX_THREADS {
        return Err(format!(
            "--threads deve estar entre {} e {}",
            MIN_THREADS, MAX_THREADS
        ));
    }
    Ok(())
}

fn cmd_copy(src: &Path, dst: &Path, threads: usize, buffer_bytes: usize) {
    let opts = Options {
        threads,
        buffer_size: buffer_bytes,
        mtime_tolerance_secs: DEFAULT_MTIME_TOLERANCE_SECS,
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let mut progress = |p: &Progress| {
        let eta = match p.eta_secs {
            Some(s) => format!("{:.0}s", s),
            None => "--".to_string(),
        };
        let file = p.current_file.clone().unwrap_or_default();
        let file = if file.chars().count() > 40 {
            let tail: String = file.chars().skip(file.chars().count() - 37).collect();
            format!("...{}", tail)
        } else {
            file
        };
        print!(
            "\r{:>5.1}% | {:>8.2} MB/s | ETA {:>4} | {}",
            p.percent, p.mb_per_s, eta, file
        );
        let _ = io::stdout().flush();
    };

    match copy_tree(src, dst, &opts, cancel, &mut progress) {
        Ok(report) => {
            println!();
            print_report(&report);
        }
        Err(e) => {
            println!();
            eprintln!("erro fatal: {}", e);
            process::exit(1);
        }
    }
}
fn cmd_bench(src: &Path, tmp: &Path, threads: &[usize], buffer_bytes: usize) {
    if tmp.exists() {
        eprintln!("erro: a pasta temporária já existe: {}", tmp.display());
        eprintln!("recusando para não apagar dados do usuário. Remova a pasta e tente novamente.");
        process::exit(1);
    }
    println!("Benchmark de cópia de: {}", src.display());
    println!("{:>8} | {:>10} | {:>10}", "threads", "tempo (s)", "MB/s");

    for &t in threads {
        let opts = Options {
            threads: t,
            buffer_size: buffer_bytes,
            mtime_tolerance_secs: DEFAULT_MTIME_TOLERANCE_SECS,
        };
        if let Err(e) = fs::create_dir_all(tmp) {
            eprintln!("erro ao criar a pasta temporária {}: {}", tmp.display(), e);
            process::exit(1);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let mut noop = |_p: &Progress| {};
        match copy_tree(src, tmp, &opts, cancel, &mut noop) {
            Ok(report) => {
                let secs = report.elapsed.as_secs_f64();
                let mb = report.copied_bytes as f64 / (1024.0 * 1024.0);
                let mbs = if secs > 0.0 { mb / secs } else { 0.0 };
                println!("{:>8} | {:>10.2} | {:>10.2}", t, secs, mbs);
                if !report.failed.is_empty() {
                    eprintln!(
                        "  aviso: {} falha(s) na rodada com {} threads",
                        report.failed.len(),
                        t
                    );
                }
            }
            Err(e) => {
                eprintln!("erro na rodada com {} threads: {}", t, e);
            }
        }
        if let Err(e) = fs::remove_dir_all(tmp) {
            eprintln!(
                "aviso: não consegui apagar a pasta temporária {}: {}",
                tmp.display(),
                e
            );
        }
    }
    println!("Concluído. Pasta temporária removida: {}", tmp.display());
}

fn cmd_scan(library: &Path, index_path: &Path, threads: usize) {
    let previous = match load_index(index_path) {
        Ok(idx) => Some(idx),
        Err(e) => {
            eprintln!("erro ao ler o índice existente: {}", e);
            eprintln!("não vou sobrescrever o índice. Corrija ou remova o arquivo e tente de novo.");
            process::exit(1);
        }
    };
    println!("Varrendo {}...", library.display());
    let start = Instant::now();
    match scan_library(library, threads, previous.as_ref()) {
        Ok((index, report)) => {
            if let Err(e) = save_index(index_path, &index) {
                eprintln!("erro ao salvar o índice: {}", e);
                process::exit(1);
            }
            let total: u64 = index.games.iter().map(|g| g.size_bytes).sum();
            println!();
            println!("Jogos:        {}", index.games.len());
            println!("Tamanho total: {:.2} GB", total as f64 / 1024.0 / 1024.0 / 1024.0);
            println!("Tempo:        {:.1}s", start.elapsed().as_secs_f64());
            println!("Avisos:       {}", report.warnings.len());
            for w in &report.warnings {
                println!("  - {}", w);
            }
            println!("Erros:        {}", report.errors.len());
            for e in &report.errors {
                println!("  - {}: {}", e.game, e.message);
            }
            println!("Índice salvo em: {}", index_path.display());
        }
        Err(e) => {
            eprintln!("erro ao varrer a biblioteca: {}", e);
            process::exit(1);
        }
    }
}

fn cmd_list(index_path: &Path) {
    match load_index(index_path) {
        Ok(index) => {
            if index.games.is_empty() {
                println!("Índice vazio (rode `scan` primeiro).");
                return;
            }
            println!("{:<24} | {:<22} | {:>8} | {:>9} | {}", "id", "título", "GB", "jogado", "exe");
            println!("{}", "-".repeat(90));
            for g in &index.games {
                let exe = g
                    .exe_override
                    .clone()
                    .or_else(|| g.exe_auto.clone())
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "{:<24} | {:<22} | {:>8.2} | {:>9} | {}",
                    g.id,
                    g.title,
                    g.size_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
                    humanize_duration(g.playtime_secs),
                    exe
                );
            }
        }
        Err(e) => {
            eprintln!("erro ao ler o índice: {}", e);
            process::exit(1);
        }
    }
}

fn cmd_set_exe(id: &str, exe: &str, index_path: &Path) {
    let mut index = match load_index(index_path) {
        Ok(idx) => idx,
        Err(e) => {
            eprintln!("erro ao ler o índice: {}", e);
            process::exit(1);
        }
    };
    let normalized = exe.replace('\\', "/");
    let in_candidates = index
        .games
        .iter()
        .any(|g| g.id == id && g.exe_candidates.iter().any(|c| c == &normalized));
    match set_exe_override(&mut index, id, Some(&normalized)) {
        Ok(()) => {
            if !in_candidates {
                println!(
                    "aviso: '{}' não está na lista de candidatos; aceitando como caminho livre do usuário.",
                    normalized
                );
            }
            if let Err(e) = save_index(index_path, &index) {
                eprintln!("erro ao salvar o índice: {}", e);
                process::exit(1);
            }
            println!("exe_override de '{}' = '{}'", id, normalized);
        }
        Err(e) => {
            eprintln!("erro: {}", e);
            process::exit(1);
        }
    }
}

fn load_config_or_exit(path: &Path) -> Config {
    match load_config(path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("erro: {}", e);
            process::exit(1);
        }
    }
}

fn cmd_config_init(library: &Path, cache: &Path, config_path: &Path) {
    let mut config = if config_path.exists() {
        match load_config(config_path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("erro ao ler a configuração existente: {}", e);
                process::exit(1);
            }
        }
    } else {
        Config::new(library.display().to_string(), cache.display().to_string())
    };
    config.library_root = library.display().to_string();
    config.cache_root = cache.display().to_string();
    if let Err(e) = validate_config(&config) {
        eprintln!("erro: {}", e);
        process::exit(1);
    }
    if let Err(e) = save_config(config_path, &config) {
        eprintln!("erro ao salvar a configuração: {}", e);
        process::exit(1);
    }
    println!("Configuração salva em {}", config_path.display());
}

fn cmd_config_set_policy(policy: &CachePolicy, config_path: &Path) {
    let mut config = load_config_or_exit(config_path);
    config.cache_policy = policy.clone();
    if let Err(e) = validate_config(&config) {
        eprintln!("erro: {}", e);
        process::exit(1);
    }
    if let Err(e) = save_config(config_path, &config) {
        eprintln!("erro ao salvar a configuração: {}", e);
        process::exit(1);
    }
    println!("Política atualizada.");
}

fn cmd_config_show(config_path: &Path) {
    let config = load_config_or_exit(config_path);
    println!("library_root: {}", config.library_root);
    println!("cache_root:   {}", config.cache_root);
    println!("threads:      {}", config.threads);
    println!("buffer_mb:    {}", config.buffer_mb);
    match &config.cache_policy {
        CachePolicy::None => println!("cache_policy: none"),
        CachePolicy::KeepLast { count } => println!("cache_policy: keep_last (count={})", count),
        CachePolicy::LimitGb { gb } => println!("cache_policy: limit_gb (gb={})", gb),
    }
}

fn humanize_last_used(ts_ms: u64) -> String {
    let diff_secs = unix_now().saturating_sub(ts_ms) / 1000;
    if diff_secs < 60 {
        "agora".to_string()
    } else if diff_secs < 3600 {
        format!("há {} min", diff_secs / 60)
    } else if diff_secs < 86400 {
        format!("há {} h", diff_secs / 3600)
    } else {
        format!("há {} dias", diff_secs / 86400)
    }
}

fn cmd_stage(id: &str, index_path: &Path, config_path: &Path) {
    let config = load_config_or_exit(config_path);
    if let Err(e) = validate_config(&config) {
        eprintln!("erro: {}", e);
        process::exit(1);
    }
    let index = match load_index(index_path) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("erro ao ler o índice: {}", e);
            process::exit(1);
        }
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let mut progress = |p: &Progress| {
        let eta = match p.eta_secs {
            Some(s) => format!("{:.0}s", s),
            None => "--".to_string(),
        };
        print!("\r{:>5.1}% | {:>8.2} MB/s | ETA {:>4}", p.percent, p.mb_per_s, eta);
        let _ = io::stdout().flush();
    };
    match stage_in(&config, &index, id, cancel, &mut progress) {
        Ok(rep) => {
            println!();
            if !rep.evicted.is_empty() {
                println!("Removidos pela política:");
                for e in &rep.evicted {
                    println!("  - {}", e);
                }
            }
            for e in &rep.eviction_errors {
                eprintln!("  aviso: {}", e);
            }
            for o in &rep.orphaned {
                eprintln!("  aviso: pasta órfã removida do registro: {}", o);
            }
            println!(
                "Copiados: {} arquivos ({})",
                rep.report.copied_files,
                human_bytes(rep.report.copied_bytes)
            );
            // Histórico de transferências (ao lado do config.json).
            let _ = record_copy(
                &history_path(config_path.parent().unwrap_or(Path::new("."))),
                &CopyRecord {
                    kind: CopyKind::Stage,
                    id: id.to_string(),
                    bytes: rep.report.copied_bytes,
                    wait_secs: rep.report.first_byte_secs,
                    copy_secs: rep.report.copy_secs,
                    cancelled: rep.report.cancelled,
                    failed: !rep.report.failed.is_empty(),
                },
            );
            println!("Pulados:  {}", rep.report.skipped_files);
            println!("Falhas:   {}", rep.report.failed.len());
            for f in &rep.report.failed {
                println!("  - {}: {}", f.path.display(), f.message);
            }
            println!("Estado:   {}", if rep.ready { "ready" } else { "staging (incompleto)" });
        }
        Err(e) => {
            eprintln!("erro: {}", e);
            process::exit(1);
        }
    }
}

fn humanize_duration(secs: u64) -> String {
    let m = secs / 60;
    let s = secs % 60;
    if m > 0 {
        format!("{}m {}s", m, s)
    } else {
        format!("{}s", s)
    }
}

fn cmd_play(id: &str, index_path: &Path, config_path: &Path) {
    let config = load_config_or_exit(config_path);
    if let Err(e) = validate_config(&config) {
        eprintln!("erro: {}", e);
        process::exit(1);
    }
    let mut index = match load_index(index_path) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("erro ao ler o índice: {}", e);
            process::exit(1);
        }
    };
    let title = index
        .games
        .iter()
        .find(|g| g.id == id)
        .map(|g| g.title.clone())
        .unwrap_or_else(|| id.to_string());

    let cancel = Arc::new(AtomicBool::new(false));
    let title_clone = title.clone();
    let mut announced = false;
    let mut progress = move |p: &Progress| {
        let eta = match p.eta_secs {
            Some(s) => format!("{:.0}s", s),
            None => "--".to_string(),
        };
        print!("\r{:>5.1}% | {:>8.2} MB/s | ETA {:>4}", p.percent, p.mb_per_s, eta);
        let _ = io::stdout().flush();
        if !announced && p.percent >= 100.0 {
            announced = true;
            println!();
            println!("Em execução: {}", title_clone);
        }
    };

    match play(&config, &mut index, id, cancel, &mut progress) {
        Ok(rep) => {
            println!();
            if let Err(e) = save_index(index_path, &index) {
                eprintln!("aviso: não consegui salvar o índice: {}", e);
            }
            println!("Fechado. Tempo desta sessão: {}", humanize_duration(rep.playtime_secs));
            // Histórico de transferências (ao lado do config.json).
            let _ = record_copy(
                &history_path(config_path.parent().unwrap_or(Path::new("."))),
                &CopyRecord {
                    kind: CopyKind::Stage,
                    id: id.to_string(),
                    bytes: rep.stage_copy.bytes,
                    wait_secs: rep.stage_copy.wait_secs,
                    copy_secs: rep.stage_copy.copy_secs,
                    cancelled: rep.stage_copy.cancelled,
                    failed: rep.stage_copy.failed,
                },
            );
            let total = index
                .games
                .iter()
                .find(|g| g.id == id)
                .map(|g| g.playtime_secs)
                .unwrap_or(0);
            println!("Total jogado: {}", humanize_duration(total));
        }
        Err(e) => {
            println!();
            let _ = save_index(index_path, &index);
            eprintln!("erro: {}", e);
            process::exit(1);
        }
    }
}

fn cmd_saves_add(id: &str, path: &str, index_path: &Path) {
    if let Err(e) = validate_user_save_path(Path::new(path), Path::new(""), Path::new("")) {
        eprintln!("erro: {}", e);
        process::exit(1);
    }
    let mut index = match load_index(index_path) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("erro: {}", e);
            process::exit(1);
        }
    };
    let game = match index.games.iter_mut().find(|g| g.id == id) {
        Some(g) => g,
        None => {
            eprintln!("erro: jogo '{}' não encontrado no índice", id);
            process::exit(1);
        }
    };
    if !game.save_paths.iter().any(|p| p == path) {
        game.save_paths.push(path.to_string());
    }
    if let Err(e) = save_index(index_path, &index) {
        eprintln!("erro ao salvar o índice: {}", e);
        process::exit(1);
    }
    println!("save adicionado: {}", path);
}

fn cmd_saves_list(id: &str, index_path: &Path) {
    let index = match load_index(index_path) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("erro: {}", e);
            process::exit(1);
        }
    };
    let game = match index.games.iter().find(|g| g.id == id) {
        Some(g) => g,
        None => {
            eprintln!("erro: jogo '{}' não encontrado no índice", id);
            process::exit(1);
        }
    };
    if game.save_paths.is_empty() {
        println!("Nenhum save do usuário cadastrado.");
    } else {
        for p in &game.save_paths {
            println!("{}", p);
        }
    }
}

fn cmd_saves_remove(id: &str, path: &str, index_path: &Path) {
    let mut index = match load_index(index_path) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("erro: {}", e);
            process::exit(1);
        }
    };
    let removed = {
        let game = match index.games.iter_mut().find(|g| g.id == id) {
            Some(g) => g,
            None => {
                eprintln!("erro: jogo '{}' não encontrado no índice", id);
                process::exit(1);
            }
        };
        let before = game.save_paths.len();
        game.save_paths.retain(|p| p != path);
        game.save_paths.len() < before
    };
    if let Err(e) = save_index(index_path, &index) {
        eprintln!("erro ao salvar o índice: {}", e);
        process::exit(1);
    }
    if removed {
        println!("save removido: {}", path);
    } else {
        println!("caminho não estava cadastrado.");
    }
}

fn cmd_saves_sync(id: &str, index_path: &Path, config_path: &Path) {
    let config = load_config_or_exit(config_path);
    if let Err(e) = validate_config(&config) {
        eprintln!("erro: {}", e);
        process::exit(1);
    }
    let index = match load_index(index_path) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("erro: {}", e);
            process::exit(1);
        }
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let r = sync_all_saves(&config, &index, id, &cancel);
    println!("Copiados:  {}", r.copied);
    println!("Pulados:   {}", r.skipped);
    println!("Conflitos: {}", r.conflicts.len());
    for c in &r.conflicts {
        println!("  - {}", c);
    }
    println!("Erros:     {}", r.errors.len());
    for e in &r.errors {
        println!("  - {}", e);
    }
}

fn cmd_cache_status(config_path: &Path) {
    let config = load_config_or_exit(config_path);
    if let Err(e) = validate_config(&config) {
        eprintln!("erro: {}", e);
        process::exit(1);
    }
    let cache_root = Path::new(&config.cache_root);
    let registry = match load_cache_state(cache_root) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("erro: {}", e);
            process::exit(1);
        }
    };
    if registry.entries.is_empty() {
        println!("Cache vazio.");
    } else {
        println!("{:<24} | {:>8} | {:<8} | {:<6} | {}", "id", "GB", "estado", "em_uso", "último uso");
        println!("{}", "-".repeat(82));
        for e in &registry.entries {
            let state = match e.state {
                CacheEntryState::Staging => "staging",
                CacheEntryState::Ready => "ready",
                CacheEntryState::Uploading => "uploading",
                CacheEntryState::LocalOnly => "local_only",
                CacheEntryState::HandedOff => "handed_off",
            };
            println!(
                "{:<24} | {:>8.2} | {:<8} | {:<6} | {}",
                e.id,
                e.size_bytes as f64 / 1024.0 / 1024.0 / 1024.0,
                state,
                if e.in_use { "sim" } else { "não" },
                humanize_last_used(e.last_used)
            );
        }
    }
    let total: u64 = registry.entries.iter().map(|e| e.size_bytes).sum();
    let total_gb = total as f64 / 1024.0 / 1024.0 / 1024.0;
    match &config.cache_policy {
        CachePolicy::LimitGb { gb } => println!("Usado: {:.2} GB de {} GB", total_gb, gb),
        _ => println!("Usado: {:.2} GB", total_gb),
    }
    match &config.cache_policy {
        CachePolicy::None => println!("Política: none"),
        CachePolicy::KeepLast { count } => println!("Política: keep_last (count={})", count),
        CachePolicy::LimitGb { gb } => println!("Política: limit_gb (gb={})", gb),
    }
    if let Some(free) = free_space_bytes(cache_root) {
        println!("Espaço livre no disco: {}", human_bytes(free));
    }
    if let Ok(orphans) = list_orphans(cache_root, &registry) {
        if !orphans.is_empty() {
            println!("Pastas órfãs:");
            for o in orphans {
                println!("  - {}", o);
            }
        }
    }
}

fn cmd_cache_remove(id: &str, force: bool, config_path: &Path) {
    let config = load_config_or_exit(config_path);
    if let Err(e) = validate_config(&config) {
        eprintln!("erro: {}", e);
        process::exit(1);
    }
    match remove_game(&config, id, force) {
        Ok(rep) => {
            if rep.removed.contains(&id.to_string()) {
                println!("Jogo '{}' removido do cache.", id);
            } else {
                println!("Jogo '{}' não estava no cache.", id);
            }
            for e in &rep.errors {
                eprintln!("  aviso: {}", e);
            }
        }
        Err(e) => {
            eprintln!("erro: {}", e);
            process::exit(1);
        }
    }
}

fn cmd_cache_enforce(config_path: &Path) {
    let config = load_config_or_exit(config_path);
    if let Err(e) = validate_config(&config) {
        eprintln!("erro: {}", e);
        process::exit(1);
    }
    match enforce_policy(&config, &[]) {
        Ok(rep) => {
            println!("Removidos: {}", rep.removed.len());
            for r in &rep.removed {
                println!("  - {}", r);
            }
            for e in &rep.errors {
                eprintln!("  aviso: {}", e);
            }
        }
        Err(e) => {
            eprintln!("erro: {}", e);
            process::exit(1);
        }
    }
}

fn print_report(r: &Report) {
    println!(
        "Copiados: {} arquivos ({})",
        r.copied_files,
        human_bytes(r.copied_bytes)
    );
    println!(
        "Pulados:  {} arquivos ({})",
        r.skipped_files,
        human_bytes(r.skipped_bytes)
    );
    println!("Falhas:   {}", r.failed.len());
    for f in &r.failed {
        println!("  - {}: {}", f.path.display(), f.message);
    }
    println!("Cancelado: {}", if r.cancelled { "sim" } else { "não" });
    println!("Tempo: {:.1}s", r.elapsed.as_secs_f64());
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{} B", n);
    }
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{:.2} {}", value, UNITS[unit])
}

fn print_usage() {
    eprintln!("Uso:");
    eprintln!("  copy_engine copy   <origem> <destino> [--threads N] [--buffer-mb N]");
    eprintln!("  copy_engine bench  <origem> <pasta_temporaria> [--threads 1,4,8,16] [--buffer-mb N]");
    eprintln!("  copy_engine scan   <biblioteca> [--index library_index.json] [--threads N]");
    eprintln!("  copy_engine list   [--index library_index.json]");
    eprintln!("  copy_engine set-exe <id> <exe_relativo> [--index library_index.json]");
    eprintln!("  copy_engine config init --library <pasta> --cache <pasta> [--config config.json]");
    eprintln!("  copy_engine config set-policy none|keep-last <N>|limit-gb <GB> [--config config.json]");
    eprintln!("  copy_engine config show [--config config.json]");
    eprintln!("  copy_engine stage <id> [--index library_index.json] [--config config.json]");
    eprintln!("  copy_engine play  <id> [--index library_index.json] [--config config.json]");
    eprintln!("  copy_engine cache status [--config config.json]");
    eprintln!("  copy_engine cache remove <id> [--force] [--config config.json]");
    eprintln!("  copy_engine cache enforce [--config config.json]");
}


