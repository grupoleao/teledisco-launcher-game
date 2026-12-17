# AGENTS.md

Leia este arquivo inteiro antes de qualquer coisa. Ele vale pra toda a conversa.

## Antes de começar
1. Leia `docs/PROJETO.md` (o que estamos construindo e as decisões já tomadas).
2. Leia `docs/PROGRESSO.md` (em que passo estamos e o que já foi validado).
3. Leia o arquivo do passo atual em `docs/` (o nome começa com `PASSO-`).

## Regras de trabalho
- Trabalhe em UM passo por vez. Só faça o que o arquivo do passo atual pede. Não adiante funcionalidade de passos futuros, nem "já deixe preparado".
- Entregue código completo. Nada de `TODO`, `unimplemented!()` ou trechos "complete aqui".
- Antes de entregar, rode `cargo build --release` e `cargo test` e só entregue se passar. Se não conseguir compilar no seu ambiente, diga isso claramente em vez de fingir que testou.
- Só biblioteca padrão do Rust, a menos que o passo diga que pode usar uma crate. Se achar que uma crate vale a pena, pergunte antes.
- Compatível com Rust 1.75 ou mais novo e com Windows 10/11 como alvo principal.
- Nunca apague dados do usuário fora das pastas que o próprio programa criou. Comandos destrutivos precisam recusar rodar quando o caminho já existe.
- Erros por arquivo não podem derrubar o programa inteiro. Nada de `unwrap()` em caminho que depende de disco, rede ou usuário.
- Se uma decisão do projeto parecer errada, avise e proponha a alternativa, mas não mude por conta própria.

## Como responder
- Português do Brasil, direto, sem enrolação.
- No fim de cada entrega: (1) como rodar no PowerShell, (2) o que foi testado e o que NÃO foi testado, (3) limitações conhecidas.
- Depois que o usuário validar, atualize o `docs/PROGRESSO.md` marcando o passo como concluído e anotando qualquer ajuste combinado.

## Onde cada coisa fica
```
CloudStage/
  AGENTS.md
  docs/
    PROJETO.md
    PROGRESSO.md
    PASSO-01-motor-de-copia.md
    (PASSO-02..05 serão adicionados um de cada vez)
  engine/        passo 1: motor de cópia (lib + CLI)
  app/           passos 4 e 5: aplicativo Tauri v2 (ainda não existe)
```
