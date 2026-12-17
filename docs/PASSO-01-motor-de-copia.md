# PASSO 1: motor de cópia

Escopo: só o motor de cópia e a linha de comando de teste. NÃO fazer interface, Tauri, scanner de jogos nem execução de jogos.

Local do código: `engine/` (crate `cloudstage-engine`, lib `cloudstage_engine`, binário `copy_engine`).
Arquivos: `engine/Cargo.toml`, `engine/src/lib.rs`, `engine/src/main.rs`.

Só biblioteca padrão. Rust 1.75 ou mais novo.

## Função principal
```rust
copy_tree(src: &Path, dst: &Path, opts: &Options, cancel: Arc<AtomicBool>,
          on_progress: &mut dyn FnMut(&Progress)) -> io::Result<Report>
```

## Requisitos
1. Varrer a origem recursivamente (arquivos e pastas, caminhos relativos, ignorar links simbólicos) e recriar as pastas no destino, inclusive as vazias.
2. Pool de threads com fila compartilhada. Padrão 8, limitado entre 1 e 16, nunca mais threads que arquivos.
3. Buffer reutilizável de 4 MB por thread, configurável.
4. Fila ordenada dos maiores arquivos pros menores.
5. Pular arquivo se o destino existe, tem o mesmo tamanho e a data de modificação difere no máximo 2 segundos (tolerância configurável).
6. Escrever em `<destino>.cstage.part`, chamar `set_len(tamanho)` antes de gravar, copiar o mtime da origem com `File::set_modified` e só então renomear pro nome final. Erro ou cancelamento apagam o `.part`. Se o tamanho da origem mudar durante a cópia, é erro.
7. Cancelamento: checar a flag a cada bloco lido. Ao cancelar, parar as threads sem deixar `.part`.
8. Erro por arquivo não derruba a cópia: acumular em `Report.failed` (caminho e mensagem). Disco cheio e destino inacessível viram falha do arquivo, sem panic.
9. Telemetria a cada 250 ms: `percent`, `bytes_done`, `bytes_total`, `mb_per_s` (média móvel exponencial), `eta_secs` (Option), `current_file`. Emitir um último progresso ao terminar.
10. `Report` com `copied_files`, `copied_bytes`, `skipped_files`, `skipped_bytes`, `failed`, `cancelled`, `elapsed`.

## Linha de comando
```
copy_engine copy  <origem> <destino> [--threads N] [--buffer-mb N]
copy_engine bench <origem> <pasta_temporaria> [--threads 1,4,8,16] [--buffer-mb N]
```
- `copy`: linha de progresso com `\r` e resumo no fim.
- `bench`: copia a mesma pasta uma vez por valor de threads, imprime tabela (threads, tempo em segundos, MB/s médio) e apaga a pasta temporária entre as rodadas e no fim. Deve RECUSAR rodar se a pasta temporária já existir.
- Parse manual dos argumentos, sem crates.

## Testes automáticos (`cargo test`)
- Copia árvore com arquivo grande, médio, pequeno, vazio e pasta vazia; confere conteúdo e que não sobrou `.part`.
- Segunda cópia pula tudo.
- Arquivo alterado na origem é recopiado.
- Cancelar no meio de um arquivo grande não deixa `.part` nem o arquivo final.

## Critério de aceite
- `cargo build --release` e `cargo test` passam.
- O usuário roda o `bench` num jogo real em `T:` e cola a tabela em `docs/PROGRESSO.md`.
- Só depois disso o passo 2 começa.

## Como rodar (PowerShell)
```
cd CloudStage\engine
cargo build --release
.\target\release\copy_engine.exe bench T:\SeuJogo D:\bench_tmp --threads 1,4,8
```
A pasta `D:\bench_tmp` não pode existir e precisa de espaço livre igual ao tamanho do jogo. Não usar o C:.
