# Benchmarks

[Português](README.pt-BR.md)

`crates/turbid-daemon/tests/bench.rs` measures what Turbid costs you while it sits between
Claude Code and your models, compares the numbers with `bench/baseline.json`, and fails when a
gated metric gets worse than `baseline * tolerance`. CI runs it in the `bench` job.

## Metrics

| Metric | What it measures |
|---|---|
| `proxy_overhead_p50_us`, `proxy_overhead_p95_us` | Latency the proxy adds to a non-streamed request, in microseconds. 300 requests go to a mock local backend that answers immediately; each one is timed through the proxy and, right before, straight to the mock. The metric is the median (p50) and the 95th percentile (p95) of the difference. The run is repeated in 3 rounds and each metric keeps its best (lowest) round. Only p50 is gated; p95 is advisory. |
| `stream_overhead_p50_us`, `stream_overhead_p95_us` | The same for 300 streamed requests whose answer is a 20-event SSE stream, read to the end. |
| `rss_growth_kb_500` | How much the daemon's resident memory (`VmRSS`) grows over 500 requests, in KB. The daemon runs inside the test process, so this is the test process's `VmRSS` before and after. Growth that keeps climbing here is a leak over a long day. |
| `cli_startup_ms` | Median wall time of `turbid --version` over 20 runs, in milliseconds. Measured on `TURBID_BENCH_CLI` when set: CI and `scripts/ci-local.sh` point it at the static musl build (`--target x86_64-unknown-linux-musl`), the binary that ships. Without it, the `turbid` binary of the same profile. Skipped, with a printed reason, when that binary is not built, unless `TURBID_BENCH_REQUIRE_CLI=1` (set in CI), which makes a missing binary fail the run. |

The gated metrics are the two p50 overheads, `rss_growth_kb_500` and `cli_startup_ms`. The p95
values are printed next to the `advisory` entries of the baseline and never fail the run: on shared
CI runners p95 moved by several times between quiet runs (900 to 3249 us on one machine). A gated
metric that is in the baseline but missing from the results also fails.

Every run writes the measured values to `target/bench-result.json` (or under
`$CARGO_TARGET_DIR`) and prints them.

## Running it

```sh
cargo build --release -p turbid-cli && cargo test --release -p turbid-daemon --test bench -- --ignored --nocapture
```

The test is `#[ignore]`, so a plain `cargo test` skips it. Run it in release mode: debug
numbers are not comparable with the baseline.

## Refreshing the baseline

```sh
cargo build --release -p turbid-cli
TURBID_BENCH_WRITE_BASELINE=1 cargo test --release -p turbid-daemon --test bench -- --ignored --nocapture
```

With `TURBID_BENCH_WRITE_BASELINE=1` the test writes the measured values to
`bench/baseline.json` (gated values under `metrics`, p95 under `advisory`) instead of comparing
them, and keeps the file's `tolerance`. Refresh it
when a change makes Turbid faster on purpose, or when the change that made it slower is
accepted, and commit the new file with that change.

The committed baseline was taken from release runs on a development machine and rounded up.
Overhead in microseconds moves a lot between machines (repeated local runs varied by about 35%),
and CI runners are slower and shared, which is why `tolerance` is 4.0: a gated metric fails only
when it is more than four times its baseline. That still catches the kind of regression this bench
exists for.

The bench found one on its first run. Both overhead metrics were about 43 ms per request:
`strace` showed that the proxy's accepted connections did not set `TCP_NODELAY`, so the last
small write of each answer (the `0\r\n\r\n` that ends a chunked body) waited about 40 ms for
the client's delayed ACK. The proxy now sets `TCP_NODELAY`, and the overhead dropped to about
0.5 ms (non-streamed) and 1 ms (streamed) per request.

## Why these numbers and not "time to first frame"

jcode advertises being "245x faster than Claude Code". That figure is the time its TUI takes to
draw its first frame (14 ms against 3437 ms, by jcode's own measurement). For a proxy, the cost a
user feels is the latency it adds to every request and the memory it holds over a long day of
work, so those are what this benchmark measures, plus how fast the `turbid` command starts.
