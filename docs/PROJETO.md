# CloudStage Launcher: visão do projeto

## O que é
Um launcher de jogos para Windows que roda jogos guardados numa unidade virtual de nuvem e os executa a partir do SSD local, com a maior velocidade de cópia possível.

A unidade virtual é o **TeleDisco** (app da Xerife Tech que monta o Telegram como unidade `T:` via WinFsp). Funciona como um HD comum no Explorador, mas por baixo baixa do Telegram. A velocidade depende da rede e do Telegram, não da linguagem de programação.

## Ciclo do jogo
1. **Stage in:** copiar a pasta do jogo de `T:\...` para o cache local (ex.: `D:\JogosCache\<Jogo>`).
2. **Executar:** abrir o `.exe` a partir do SSD, com a pasta do exe como diretório de trabalho.
3. **Monitorar:** esperar o jogo e todos os processos filhos terminarem (usar Job Object do Windows) e contar o tempo jogado.
4. **Stage out:** copiar os saves novos ou modificados de volta pra nuvem.
5. **Limpeza:** aplicar a política configurada (padrão: cache inteligente LRU).

## Stack
- Backend: Rust, só biblioteca padrão sempre que der.
- Telegram próprio (crate `tg/`): Rust + `grammers` (MTProto) + `tokio`, independente do Xerife (ver `docs/TELEGRAM.md`).
- Interface (passo 4): Tauri v2 com frontend leve em HTML/CSS/TypeScript.
- Empacotamento (passo 5): executável portátil (config.json ao lado do exe) e instalador NSIS.

## Decisões já tomadas (não mudar sem avisar)
- **Desenvolvimento em passos pequenos**, cada um validado pelo usuário antes do próximo.
- **Verificação incremental** compara tamanho e data de modificação com tolerância de 2 segundos, porque drives virtuais mudam o mtime. Ao copiar, a data da origem é aplicada no destino.
- **Escrita atômica:** cada arquivo vai pra `nome.cstage.part` e só ganha o nome final depois de copiado inteiro.
- **Paralelismo:** padrão 8 threads, entre 1 e 16, mas esse padrão só vale se o benchmark do passo 1 mostrar ganho no TeleDisco real. Jogos costumam ter poucos arquivos gigantes, então o ganho pode ser pequeno.
- **Todos os locais (biblioteca e cache) são escolhidos pelo usuário em config.json, sem caminhos fixos no código. A política de cache é configurável: none (sem cache, apaga ao fechar), keep_last (guarda os N jogos usados mais recentemente, N=1 equivale a só o último jogo aberto) e limit_gb (teto em GB com LRU: apaga os menos usados recentemente quando falta espaço). Padrão de config nova: limit_gb com 80. Liberar espaço manualmente existe sempre.**
- **Saves:** muitos jogos salvam em `AppData` ou `Documentos`, não na pasta do jogo. O usuário precisa poder cadastrar caminhos de save por jogo. Procurar só `Saves`/`SaveGame` dentro da pasta do jogo não basta.
- **Monitoramento de processos:** Job Object, pra pegar bootstrappers que abrem outro exe.
- Detectar o exe principal ignorando `unins*`, `crashhandler*`/`crashreport*`/`crashreporter*`/`crashpad*`/`crashsender*`, `dxsetup*`, `vcredist*`, `ue4prereq*`, `UnityCrashHandler*`, e permitir trocar manualmente (um exe cujo nome, sem extensão, é igual ao da pasta do jogo nunca é descartado).
- **Telegram próprio:** o CloudStage terá cliente MTProto próprio (crate `tg/`), com autenticação, sessão, upload, download e indexação próprios, sem depender do Xerife nem da unidade `T:` para as transferências. Biblioteca escolhida: `grammers` + `tokio` (introduz async, fora do "só std" — decisão aprovada). O upload/download atuais via `T:` são preservados. Detalhes em `docs/TELEGRAM.md`.

## Limitações assumidas
- Jogos que dependem de instalador, registro do Windows, redistribuíveis ou DRM (Steam, launchers próprios) podem não rodar só por estarem copiados. O foco são jogos portáteis.
- A nuvem não é backup. Se a conta do Telegram for limitada, o acesso se perde.
- O executável não será assinado digitalmente, então o SmartScreen e alguns antivírus podem reclamar.
- O disco C: do usuário tem pouco espaço livre. O cache deve ficar em outro disco.

## Casos de erro que precisam ser tratados
Disco local cheio no meio da cópia, `T:` desmontada ou lenta, cópia interrompida (deve poder retomar sem recomeçar do zero, graças à verificação incremental), arquivo que muda durante a cópia.
