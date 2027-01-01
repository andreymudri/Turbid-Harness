#!/usr/bin/env bash
# Runs the always-on jobs of .github/workflows/ci.yml on this machine, one after another, at
# low priority and with few build jobs, so a push only goes out green.
#
#   scripts/ci-local.sh                 # check, bench, chat-gates, deny
#   scripts/ci-local.sh check deny      # only those jobs
#
# CI_LOCAL_JOBS sets cargo's -j (default 4). The e2e-ollama and delegation-check jobs need a
# real Ollama or an API key and are not run here.
set -euo pipefail

cd "$(dirname "$0")/.."

export CARGO_TERM_COLOR=always
export RUSTFLAGS="-D warnings"
jobs="${CI_LOCAL_JOBS:-4}"
cargo=(nice -n 19 cargo)

step() {
  printf '\n\033[1m== %s\033[0m\n' "$*"
}

check() {
  step "check: fmt"
  "${cargo[@]}" fmt --all -- --check
  step "check: clippy"
  "${cargo[@]}" clippy --locked -j "$jobs" --workspace --all-targets -- -D warnings
  step "check: test"
  "${cargo[@]}" test --locked -j "$jobs" --workspace
}

bench() {
  # Startup is measured on the static musl build, the binary that ships (as in CI).
  local musl=x86_64-unknown-linux-musl
  step "bench: build ($musl)"
  rustup target list --installed | grep -qx "$musl" || rustup target add "$musl"
  "${cargo[@]}" build --locked -j "$jobs" --release --target "$musl" -p turbid-cli
  step "bench: run"
  TURBID_BENCH_REQUIRE_CLI=1 TURBID_BENCH_CLI="${CARGO_TARGET_DIR:-target}/$musl/release/turbid" \
    "${cargo[@]}" test --locked -j "$jobs" --release \
    -p turbid-daemon --test bench -- --ignored --nocapture
}

chat_gates() {
  # The same packages in every command, as in CI: with others, cargo builds the crates again.
  local packages=(-p turbid-engine -p turbid-chat -p turbid-cli)
  local terminal=(--test pty --test recover_pty --test perf --test theme_lint --test real_launcher)
  step "chat-gates: build"
  "${cargo[@]}" build --locked -j "$jobs" --release "${packages[@]}" \
    --bins "${terminal[@]}" --test privacy_model
  step "chat-gates: pty, recovery, perf, theme lint, real launcher"
  "${cargo[@]}" test --locked -j "$jobs" --release "${packages[@]}" "${terminal[@]}" \
    -- --include-ignored --test-threads=1 --nocapture
  step "chat-gates: privacy model (200,000 cases)"
  PROPTEST_CASES=200000 "${cargo[@]}" test --locked -j "$jobs" --release \
    "${packages[@]}" --test privacy_model
}

deny() {
  step "deny"
  if ! command -v cargo-deny >/dev/null; then
    echo "cargo-deny is not installed; install it with: cargo install cargo-deny --locked" >&2
    return 1
  fi
  nice -n 19 cargo deny check
}

selected=("$@")
if [ ${#selected[@]} -eq 0 ]; then
  selected=(check bench chat-gates deny)
fi
for job in "${selected[@]}"; do
  case "$job" in
    check) check ;;
    bench) bench ;;
    chat-gates) chat_gates ;;
    deny) deny ;;
    *)
      echo "unknown job: $job (use check, bench, chat-gates or deny)" >&2
      exit 2
      ;;
  esac
done
step "all green: ${selected[*]}"
