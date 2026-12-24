# Milestones

## M1 Read-only agent access
Files: `apps/openobsidian-cli/**`, `crates/engine` (read-only open), `xtask/src/main.rs` if cli needs `platform`, docs.
- `search`, `read`, `backlinks`, `tags` subcommands with `--vault` and `--json`; `mcp` serves the same over stdio.
- No command writes inside the vault or runs write recovery; a test compares vault bytes before and after.
- Paths outside the vault and `.obsidian`, `.git`, `.trash` are refused, with tests.

## M2 Retrieval
Files: `crates/engine/src/retrieval/**`, `index.rs`, `crates/testkit/**`, CLI.
- Passages by heading; Unicode tokens, stop words, BM25-style ranking; results cite path, revision, lines.
- `status` retired/archived, `supersedes`, `visibility: private`, project and exclusions are honoured; each tested.
- A `--budget` character limit is never exceeded.
- A fixed corpus of 30+ queries under `crates/testkit/` reaches Recall@5 >= 0.95 and Recall@1 >= 0.75.

## M3 Session context and handoff
Files: `crates/engine/src/context.rs`, CLI, `docs/agents/**` (skill file, Claude Code and Codex hook snippets).
- `context` assembles rules, open threads and last handoff from a configurable vault folder within a budget.
- Clipped sources are marked with the path to read; content is labelled as data, not instructions.
- Missing companion notes give empty sections, not an error.

## M4 Proposed changes
Files: `crates/engine/src/ai/changes.rs`, CLI/MCP, `crates/ui-egui/**`.
- `propose` stores a change set in app data; nothing in the vault changes until accepted in the app.
- Review shows per-file diff with accept and reject; apply is revision-checked; a stale file is refused.
- Applied changes can be undone; undo refuses if the file changed since.
- Task completion and receipts are proposal types that carry evidence paths.

## M5 Health and capture
Files: `crates/engine/src/health.rs`, CLI, `ui-egui` only if a report view is small.
- `doctor` lists unresolved and ambiguous links, orphans, identical duplicates and stale tasks, without writing.
- `capture` proposes a timestamped inbox note marked untrusted, through the M4 path.

## M6 Open items from M1-M5
Files: `crates/engine/**`, `apps/openobsidian-cli/**`, `docs/agents/**`, `crates/ui-egui` (watcher test only),
`.agents/tasks/2026-10-07/audit-obsidian-vault-roundtrip.ts` (the one exception to the no-edit rule).
- A note with `visibility: private`, or an unreadable visibility value, is not reachable by any agent surface:
  `read`, `search`, `backlinks`, `tags`, `context`, `doctor`, `propose`, `capture` evidence, and the MCP tools.
  Its path, title, links, tags and text do not appear in output; links to it are not reported as unresolved. Tested.
- The app itself is unaffected, and a person can still apply or undo a proposal if the note became private later.
- The watcher test `egui_reconciles_an_external_note_change_from_the_watcher_without_manual_refresh` is made
  reliable by fixing its cause. No ignoring, retrying the whole test, or dropping what it asserts.
- The Obsidian round-trip passes because the authored fixture matches what Obsidian itself writes. The comparison
  of vault bytes is not loosened and no file is excluded from it.
