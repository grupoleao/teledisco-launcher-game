//! Binário auxiliar de teste: espera N segundos, escreve um arquivo de marca na
//! pasta atual e, opcionalmente, abre uma cópia de si mesmo como "neto".

use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // Modo neto: `--child N` → espera N segundos e escreve marker_child.txt.
    if args.len() >= 3 && args[1] == "--child" {
        let secs: u64 = args[2].trim().parse().unwrap_or(1);
        std::thread::sleep(Duration::from_secs(secs));
        let _ = std::fs::write("marker_child.txt", "ok");
        return;
    }

    // Modo save: `--savesave` → grava SaveGame/slot1.sav na pasta atual.
    if args.len() >= 2 && args[1] == "--savesave" {
        let _ = std::fs::create_dir_all("SaveGame");
        let _ = std::fs::write("SaveGame/slot1.sav", "savedata");
        return;
    }

    // Modo principal: lê `fake_game.ini` da pasta atual (que é a pasta do exe).
    let mut wait_secs: u64 = 1;
    let mut child_wait_secs: u64 = 0;
    if let Ok(content) = std::fs::read_to_string("fake_game.ini") {
        for line in content.lines() {
            if let Some(v) = line.strip_prefix("wait_secs:") {
                wait_secs = v.trim().parse().unwrap_or(1);
            }
            if let Some(v) = line.strip_prefix("child_wait_secs:") {
                child_wait_secs = v.trim().parse().unwrap_or(0);
            }
        }
    }

    std::thread::sleep(Duration::from_secs(wait_secs));
    let _ = std::fs::write("marker.txt", "ok");

    if child_wait_secs > 0 {
        if let Ok(exe) = std::env::current_exe() {
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("--child").arg(child_wait_secs.to_string());
            // Espera o neto terminar (o Job Object rastreia os dois).
            let _ = cmd.status();
        }
    }
}
