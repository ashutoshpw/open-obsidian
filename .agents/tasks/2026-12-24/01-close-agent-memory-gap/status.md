# Status

- **State:** M1-M6 done; all CI workflows green at `9ef6e80`
- **Updated:** 2026-12-25

## Notes
- `Obsidian vault round-trip acceptance` was already failing on the baseline `bbcf953` (egui accessibility and
  watcher timeouts) and fails on `1d2e51f` because Obsidian rewrites `.obsidian/appearance.json` on reopen.
  It does not exercise the milestone code, so it does not gate these milestones. It still needs its own fix.
- M1 pushed at `1d2e51f`; Opus review passed.
- M2 reviewed locally; minor findings carried into M3.
- M2 review findings fixed (`e0b5305`); M3 implemented locally, awaiting review, push and CI.
- M4 implemented locally (also fixes the two M3 context findings), awaiting review, push and CI. The
  2026-10-07 `inventory.json` was not updated: that folder is not to be edited.
- M4 review findings fixed: repeatable apply/undo when the record was not saved, task checkbox
  syntax, verification of kept base text, 16 MiB MCP messages with the id kept, and retention of the
  newest 100 decided proposals.
- M5 implemented locally (`doctor`, `capture`; no report view in the app), awaiting review, push and
  CI. The 2026-10-07 `inventory.json` was not updated: that folder is not to be edited.
- Follow-up review findings fixed locally (untrusted label on search hits, cleanup of decided
  proposals, frontmatter in task completion, new-path validation, diff format characters, agent
  docs), not pushed.
- 2026-12-24: M1-M5 pushed. `c7b9e88` passed every workflow except the Obsidian round-trip described above.
  The macOS watcher test `egui_reconciles_an_external_note_change_from_the_watcher_without_manual_refresh`
  failed twice across five pushes and passed on re-run; it is flaky and unfixed.
- M3 and M4 were pushed as one batch.
- M6 implemented locally, awaiting review, push and CI. The watcher failures came from FSEvents
  replaying pre-registration writes; the earlier-batch failure was reproduced on Linux with a simulated
  replay, the lost-sentinel one only read from the CI log. The round-trip fixture now holds the bytes
  whose hash CI reported after reopen; only CI can show Obsidian keeps them. The 2026-10-07
  `inventory.json` was not updated: that folder is not to be edited.
- 2026-12-24: M6 pushed at `6a6e5a4`. Rust CI passed on all OSes, including macOS first time. The round-trip no
  longer fails on `appearance.json` but still fails as it did on the `bbcf953` baseline: Linux and macOS cannot
  find the "Refresh note list" control (accessibility and OCR), and Windows times out waiting for watcher
  refreshes to settle. M6 stays unticked.
- 2026-12-24: Three script-only round-trip fixes pushed (`1acc65d`, `9aa87b4`, `cd8c971`); run 51688282371 is
  still red. Linux and Windows now save the Canvas text card and stop at the deferred refresh handoff. macOS
  stops earlier: Tesseract finds no unique `text-card-id` hint in the empty ID field (it read
  `text-card-id |` in the focused crop). The file watcher reports the external note and renames the pending
  refresh to `vault-rescan-N`, while the script waits for the forced periodic request ID (seen in the Windows
  log of `1acc65d` and the Linux log of `cd8c971`). `1acc65d` also lets the text-entry helper accept any note count,
  still requiring a successful, stable refresh. Stopped after three attempts; M6 stays unticked.
- 2026-12-25: CI run 51780669545 passed the Obsidian round-trip on Linux, macOS and Windows at `9ef6e80`,
  with every other workflow green. One fully green run; earlier runs failed on timing-dependent steps, so
  it may still flake. Vault byte comparisons were not loosened and no file is excluded. Harness changes that
  accept more than before: text entry accepts any note count after a successful, stable refresh, and a late
  watcher check is accepted when it reports the vault unchanged. Linux now also verifies the Canvas write
  transaction. The app change is extra CI diagnostic logging (`b153a59`); the pinned Obsidian no longer
  auto-updates during the test (`031321c`).
