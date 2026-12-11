# Gates checklist for Andrey

> [Leia em português](gates-checklist.pt-BR.md)

Everything Claude could check without your hardware, accounts or judgement is in the milestone
reports ([M1](m1.md), [M2](m2.md), [M3](m3.md)). These are the checks that need you. They are in
the order that unblocks the most.

## Before you start

- [ ] Build and install: `cargo install --path crates/turbid-cli` (puts `turbid` on PATH).
- [ ] `turbid init` in a repo, then `turbid doctor --fix`. Expect your Ollama backend and the
      Qwen3 8B model to be found.
- [ ] `turbid probe local:<name>` on `richardyoung/qwen3-8b-abliterated:Q4_K_M`. Note which
      classes pass. On the 8 GB card, `compaction` may fail on context size; that is expected.

## M1: subscription mode

- [ ] A full working day with `turbid run` on your subscription. Pass: no broken sessions, and
      Claude delegates at least some exploration to `local_explore` (check `turbid traces`).
- [ ] Optional, costs tokens: add an `ANTHROPIC_API_KEY` secret to the repo and run the
      `delegation-check` CI job manually. It checks that headless Claude Code calls the local tools.
- [ ] Start a game and confirm the GPU scheduler pauses local work (status shows paused), then
      resumes when you quit.
- [ ] systemd socket activation: `systemctl --user enable --now turbid.socket`, then kill the daemon
      during a session and check that requests queue and recover.
- [ ] The TUI (`turbid`) against the live daemon: Overview, Traffic, Probes, Proposals, Incidents.
- [ ] The real vault-mcp: `turbid doctor` shows it, and `local_ask` answers with vault citations.

## M2: API-key mode

- [ ] `turbid run --api-key` for a day with `auxiliary` and `compaction` routed to Qwen3 8B.
      Pass: no broken sessions, and `turbid why` explains every route.
- [ ] Check that Claude Code really sends `x-claude-code-request-class` (Traffic shows classes
      other than `main`).
- [ ] Privacy routing on a repo with a `local_only` folder: that content never reaches Claude
      (traces show local targets or a refusal).
- [ ] Approve one Tuner proposal (`turbid proposals`) and check that the diff landed in the right
      file with your comments intact.

## M3: reliability and self-repair

- [ ] The `/turbid:status`, `/turbid:why`, `/turbid:pin`, `/turbid:auto` and `/turbid:proposals`
      commands inside a real `turbid run` session.
- [ ] Turn one real incident into a merged fix PR: set `self_repair.repo` to your Turbid-Harness
      checkout, run `turbid improve <id>`, review the draft PR (failing test first, then the fix),
      merge it yourself. This needs `claude` and `gh` signed in and spends tokens.
- [ ] A Spark-class or rented GPU passing the `subagent` probe (vLLM or SGLang with a larger
      model is the likely setup: `kind = "vllm"` or `"sglang"` in `[backends]`).
- [ ] Optional: `features.otel = true` with a local collector (for example
      `grafana/otel-lgtm`), and check that spans arrive with no prompt text.
- [ ] Optional, when the vault is no longer read-only for development: `vault.learn = true`, and
      confirm that `vault_learn` accepts `{domain, title, body, preview}` (this was only checked
      against a fake server).

## Decisions only you can make

- [ ] Whether to add the `ANTHROPIC_API_KEY` CI secret (the `delegation-check` job spends tokens).
- [ ] When to lift "no releases or publishing" (signed releases and self-update, ADR-022, were
      left out on purpose).
- [ ] Whether the sandbox SSH signing key stays on your GitHub account. It lives in an ephemeral
      sandbox; once this sandbox is gone you can remove it.
