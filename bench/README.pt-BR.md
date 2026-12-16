# Benchmarks

[English](README.md)

`crates/turbid-daemon/tests/bench.rs` mede quanto o Turbid custa enquanto fica entre o Claude
Code e os seus modelos, compara os números com `bench/baseline.json` e falha quando uma métrica
monitorada fica pior que `baseline * tolerance`. A CI roda o teste no job `bench`.

## Métricas

| Métrica | O que mede |
|---|---|
| `proxy_overhead_p50_us`, `proxy_overhead_p95_us` | Latência que o proxy acrescenta a uma requisição sem streaming, em microssegundos. 300 requisições vão para um backend local simulado que responde na hora; cada uma é cronometrada pelo proxy e, logo antes, direto no mock. A métrica é a mediana (p50) e o percentil 95 (p95) da diferença. A medição roda em 3 rodadas e cada métrica fica com a melhor (menor). Só o p50 é monitorado; o p95 é apenas informativo. |
| `stream_overhead_p50_us`, `stream_overhead_p95_us` | O mesmo para 300 requisições com streaming cuja resposta é um stream SSE de 20 eventos, lido até o fim. |
| `rss_growth_kb_500` | Quanto a memória residente do daemon (`VmRSS`) cresce em 500 requisições, em KB. O daemon roda dentro do processo do teste, então é o `VmRSS` do processo do teste antes e depois. Crescimento que não para aqui é vazamento ao longo de um dia. |
| `cli_startup_ms` | Mediana do tempo de parede de `turbid --version` em 20 execuções, em milissegundos. Medida no `TURBID_BENCH_CLI` quando definido: a CI e o `scripts/ci-local.sh` apontam para o build estático musl (`--target x86_64-unknown-linux-musl`), o binário que é publicado. Sem ele, o binário `turbid` do mesmo perfil. Pulada, com o motivo impresso, quando esse binário não foi compilado, a menos que `TURBID_BENCH_REQUIRE_CLI=1` (definido na CI), que faz um binário ausente falhar a execução. |

As métricas monitoradas são os dois overheads p50, `rss_growth_kb_500` e `cli_startup_ms`. Os
valores de p95 são impressos ao lado das entradas `advisory` do baseline e nunca fazem a execução
falhar: nos runners compartilhados da CI o p95 variou várias vezes entre execuções tranquilas (de
900 a 3249 us numa mesma máquina). Uma métrica monitorada que está no baseline mas falta nos
resultados também falha.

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
em vez de compará-los (valores monitorados em `metrics`, p95 em `advisory`), e mantém a `tolerance` do arquivo. Atualize quando uma mudança deixar o
Turbid mais rápido de propósito, ou quando a mudança que o deixou mais lento for aceita, e
commite o arquivo novo junto com essa mudança.

O baseline commitado veio de execuções em release numa máquina de desenvolvimento, arredondadas
para cima. Overhead em microssegundos varia muito entre máquinas (execuções locais repetidas
variaram uns 35%), e os runners da CI são mais lentos e compartilhados, por isso a `tolerance` é
4.0: uma métrica monitorada só falha quando passa de quatro vezes o baseline. Isso ainda pega o tipo de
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
