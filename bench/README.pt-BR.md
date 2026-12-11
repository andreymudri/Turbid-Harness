# Benchmarks

[English](README.md)

`crates/turbid-daemon/tests/bench.rs` mede quanto o Turbid custa enquanto fica entre o Claude
Code e os seus modelos, compara os números com `bench/baseline.json` e falha quando uma métrica
fica pior que `baseline * tolerance`. A CI roda o teste no job `bench`.

## Métricas

| Métrica | O que mede |
|---|---|
| `proxy_overhead_p50_us`, `proxy_overhead_p95_us` | Latência que o proxy acrescenta a uma requisição sem streaming, em microssegundos. 300 requisições vão para um backend local simulado que responde na hora; cada uma é cronometrada pelo proxy e, logo antes, direto no mock. A métrica é a mediana (p50) e o percentil 95 (p95) da diferença. |
| `stream_overhead_p50_us`, `stream_overhead_p95_us` | O mesmo para 300 requisições com streaming cuja resposta é um stream SSE de 20 eventos, lido até o fim. |
| `rss_growth_kb_500` | Quanto a memória residente do daemon (`VmRSS`) cresce em 500 requisições, em KB. O daemon roda dentro do processo do teste, então é o `VmRSS` do processo do teste antes e depois. Crescimento que não para aqui é vazamento ao longo de um dia. |
| `cli_startup_ms` | Mediana do tempo de parede de `turbid --version` em 20 execuções, em milissegundos. Pulada, com o motivo impresso, quando o binário `turbid` do mesmo perfil não foi compilado. |

Toda execução grava os valores medidos em `target/bench-result.json` (ou dentro de
`$CARGO_TARGET_DIR`) e os imprime.

## Como rodar

```sh
cargo build --release -p turbid-cli && cargo test --release -p turbid-daemon --test bench -- --ignored --nocapture
```

O teste é `#[ignore]`, então um `cargo test` comum o pula. Rode em modo release: números de
debug não são comparáveis com o baseline.

## Atualizando o baseline

```sh
cargo build --release -p turbid-cli
TURBID_BENCH_WRITE_BASELINE=1 cargo test --release -p turbid-daemon --test bench -- --ignored --nocapture
```

Com `TURBID_BENCH_WRITE_BASELINE=1` o teste grava os valores medidos em `bench/baseline.json`
em vez de compará-los, e mantém a `tolerance` do arquivo. Atualize quando uma mudança deixar o
Turbid mais rápido de propósito, ou quando a mudança que o deixou mais lento for aceita, e
commite o arquivo novo junto com essa mudança.

O baseline commitado veio de execuções em release numa máquina de desenvolvimento, arredondadas
para cima. Overhead em microssegundos varia muito entre máquinas (execuções locais repetidas
variaram uns 35%), e os runners da CI são mais lentos e compartilhados, por isso a `tolerance` é
4.0: uma métrica só falha quando passa de quatro vezes o baseline. Isso ainda pega o tipo de
regressão para o qual este benchmark existe.

O benchmark achou uma logo na primeira execução. As duas métricas de overhead davam cerca de
43 ms por requisição: um `strace` mostrou que as conexões aceitas pelo proxy não ligavam
`TCP_NODELAY`, então a última escrita pequena de cada resposta (o `0\r\n\r\n` que fecha um corpo
chunked) esperava uns 40 ms pelo ACK atrasado do cliente. O proxy agora liga `TCP_NODELAY`, e o
overhead caiu para cerca de 0,5 ms (sem streaming) e 1 ms (com streaming) por requisição.

## Por que esses números e não "tempo até o primeiro frame"

O jcode se anuncia como "245x mais rápido que o Claude Code". Esse número é o tempo que a TUI
dele leva para desenhar o primeiro frame (14 ms contra 3437 ms, medição do próprio jcode). Para um
proxy, o custo que o usuário sente é a latência acrescentada a cada requisição e a memória
ocupada num dia longo de trabalho, então é isso que este benchmark mede, mais a velocidade com
que o comando `turbid` inicia.
