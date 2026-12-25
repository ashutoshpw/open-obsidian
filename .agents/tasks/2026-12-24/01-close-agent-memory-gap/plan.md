# Close the agent-memory gap with AvenoxBeyin

**Date:** 2026-12-24
**Task:** 01-close-agent-memory-gap

## Objective
An AI agent can search and read an OpenObsidian vault, resume from earlier sessions, and propose
changes that a person previews before they land. Built in the Rust app, on `main`, in small commits.

## Context
- Baseline is `origin/main` `bbcf953` (Rust/egui), where `rust.yml` passed. Local `main` was 942 behind, 14 ahead.
- 9 of 11 compared areas are missing and 2 partial in Rust: [references/gaps.md](references/gaps.md).
- Rules that bind: preview for every AI/CLI write (D11, `config/launch-contract.json`); MCP/CLI goes through
  the same broker and change journal (A09, AI-002); autonomy and mobile excluded; layer map in `xtask`.
- CI is the only acceptance evidence. Push once per finished milestone, one batch in flight.
- Approved by the user on 2026-12-24: merge `origin/main`, push after each reviewed milestone, and run local
  `cargo` checks before commits (an exception to the 2026-10-07 goal; still not acceptance evidence).

## Approach
Build on the R5 layout (`crates/engine/src/retrieval/`, `.../ai/changes.rs`) so no second copy appears.
No new third-party dependency. MCP over stdio only, no listening socket. No rows added to the
2026-10-07 ledger (its validator rejects new IDs); progress lives in this folder.
Run [milestone.workflow.js](milestone.workflow.js) once per milestone; push and check CI between runs.

## Steps
- [x] M0 Merge `origin/main` into local `main` (trial merge was clean); commit this folder
- [x] M1 Read-only agent access: CLI + stdio MCP
- [x] M2 Retrieval that respects memory metadata, with a recall test set
- [x] M3 Session context and handoff
- [x] M4 Agent-proposed changes with in-app preview, apply, undo; receipts
- [x] M5 Vault health report and inbox capture
- [x] M6 Private notes blocked everywhere, flaky watcher test, red round-trip check

## Acceptance criteria
Per milestone: [references/milestones.md](references/milestones.md). Every milestone also needs an Opus
review with no blocking finding and a green CI batch on the pushed SHA.

## Not in this plan
- Provider-backed drafting, credentials, secret redaction: R5, needs HTTP and keychain crate choices.
- Installer, updater, rollback: R6, needs signing access.
- HTTP ingest server, phone capture, global shortcut: no decision allows a server; mobile is excluded.

## References
- [references/gaps.md](references/gaps.md) - Rust status of the 11 areas, with paths
- [references/milestones.md](references/milestones.md) - scope, files and acceptance per milestone
