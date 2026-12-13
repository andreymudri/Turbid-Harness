# Turbid chat C4: visual redesign (direction C+)

## Statement

Andrey, 2026-12-13: "funcionou, mas a interface é muito simplória". Of three mock directions he
picked C (timeline), "mas ainda falta algo"; of the six C+ additions he answered "todos". Later:
"o painel lateral ainda precisa de melhorias" (panel variant pending his pick).

## Acceptance

- A1 Every turn starts with a separator line: turn number, route, duration, cost ("free" on local).
- A2 A rail column left of the transcript takes the colour of the route each block ran on; a turn
  after a local->Claude switch says in its separator that nothing local was sent; earlier turns stay
  visible (folded), never sent.
- A3 Inline code is highlighted; headings bold; tables box-drawn.
- A4 Finished tool runs fold into one line ("▸ 3 tools ✓ Grep ✓ Read ✓ Edit config.rs +2 −1");
  Alt+Up/Down selects, Enter opens (diff inline with line numbers); Ctrl+O opens all.
- A5 Streaming text ends with a cursor in the route colour.
- A6 Status bar in blocks: route, model, mode, context meter; key hints on the right.
- A7 Header line: project, branch, session, duration, cost. Right column at wide widths.
- A8 NO_COLOR keeps every distinction readable (glyphs, reverse video). Theme lint, perf gates
  (first frame <50 ms, key->frame p99 <16 ms, scroll p99 <16 ms, RSS <60 MB) stay green.

## Global Constraints

- Colours only in crates/turbid-tui/src/theme.rs.
- Privacy invariants of C1-C3 unchanged: blocks from a previous session never reach a new one
  (rewind ids, queue, images).
- Commits as andreymudri, no Claude attribution.

### Task 1: theme tokens, turn model, rail, separators, folding, cursor

**Files:**
- Modify: `crates/turbid-tui/src/theme.rs`
- Modify: `crates/turbid-chat/src/transcript.rs`
- Modify: `crates/turbid-chat/src/markdown.rs`
- Modify: `crates/turbid-chat/src/state.rs`
- Test: `crates/turbid-chat/tests/visual.rs`

- [x] Side per block, Kind::Turn, units (block / tool group / folded turn), gaps with rail.

### Task 2: header, powerline status bar, right column

**Files:**
- Modify: `crates/turbid-chat/src/view.rs`
- Modify: `crates/turbid-chat/src/run.rs`
- Test: `crates/turbid-chat/tests/snapshots.rs`

**Depends:** T1

- [x] Header, status segments, panel (variant per Andrey's pick).
