# Progresso

Atualize este arquivo ao fim de cada passo validado.

| Passo | O que é | Status |
|---|---|---|
| 1 | Motor de cópia paralela + CLI com benchmark (`engine/`) | Concluído |
| 2 | Scanner de jogos, detecção do exe principal, índice `library_index.json` | Concluído |
| 3a | Configuração, stage in e cache com política | Implementado e testado em disco local (47 testes). Validação no T: real pendente, será feita junto com o teste do 3b |
| 3b | Executar com Job Object e tempo jogado | Em andamento |
| 3c | Saves e limpeza automática após fechar | Não iniciado |
| 4 | Interface Tauri v2 (biblioteca, cards, progresso, configurações) | Não iniciado |
| 5 | Empacotamento: exe portátil e instalador NSIS | Não iniciado |
| T1 | Cliente Telegram próprio: autenticação, sessão, canais, indexação (`tg/`) | Implementado e testado offline; validação real no Telegram pendente |
| T2 | Motores de upload/download Telegram + concorrência/configuração (`tg/`) | Implementado e testado offline; validação real pendente |
| T3 | Ligar motores Telegram ao stage in/out do engine | Não iniciado |

## Resultado do benchmark (rodado em 2026-12-15, subpasta de 506 MB no T:, destino C:\bench_tmp)
Comando: `copy_engine.exe bench "T:\DRAGON BALL Sparking! ZERO (2024)\DRAGON BALL Sparking! ZERO" C:\bench_tmp --threads 1,4,8,1`

| threads | tempo (s) | MB/s |
|---|---|---|
| 1 | 5.37 | 94.25 |
| 4 | 0.64 | 795.20 |
| 8 | 0.58 | 876.22 |
| 1 (repetida) | 1.58 | 319.62 |

Conclusão sobre o número padrão de threads: Ajuste do número de threads continua aberto: os números de 4 e 8 threads foram inflados pelo cache do TeleDisco (a repetição final com 1 thread ficou 3,4x mais rápida que a primeira). Refazer o teste frio quando a biblioteca tiver mais jogos, cada configuração em uma pasta nunca lida. Padrão segue 8, configurável.

## Ajustes combinados durante o desenvolvimento
(nenhum ainda)
