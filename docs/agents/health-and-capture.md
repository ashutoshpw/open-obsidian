# Vault health and capture

## Health report

```sh
openobsidian-cli doctor --vault "/path/to/vault" [--stale-days 30] [--json]
```

The MCP tool `doctor` takes `stale_days`. Nothing is written or fixed; the report lists:

| Finding | Meaning |
| --- | --- |
| Unresolved link | A link or embed in a note that no vault file matches |
| Ambiguous link | A link that several files match |
| Orphan | A note no other note links to and that links to no other file |
| Identical files | Non-empty files, of any kind, with the same bytes |
| Stale task | An open `- [ ]` item in a note not modified for `--stale-days` days |

- Staleness is the age of the whole note from its file modification time, not of the task.
  Copying, syncing or cloning a vault can reset that time.
- Only links written in Markdown notes are followed, so a note that only a canvas refers to can
  be listed as an orphan.
- Files over 4 MiB, notes that are not UTF-8 and folders that cannot be listed are named in
  `skipped`. `.obsidian`, `.git` and `.trash` are not checked.
- Like `read`, the report covers retired and superseded notes, and leaves out
  [private ones](read-access.md#private-notes).
- The report is available from the CLI and MCP only; the app has no report view.
- Some links that may work elsewhere are listed as unresolved: relative paths with `../`, paths
  that start with `/`, and targets that differ from the file name only in letter case.
- Links inside comments (`%% %%`, `<!-- -->`) and math are checked like any other.
- Tasks inside blockquotes and callouts are not reported.

## Capture

```sh
openobsidian-cli capture "an idea" --vault "/path/to/vault" [--folder inbox] [--source chat]
some-command | openobsidian-cli capture --vault "/path/to/vault"
```

Over MCP, call `propose` with `"type": "capture"`, `content`, and optionally `folder` and
`source`.

A capture is a [proposed change](proposed-changes.md): a new note named by the UTC time, such as
`inbox/2026-12-24-101112-345.md`, which exists only after you accept it in the app. Its
frontmatter records `captured`, `trust: untrusted` and the `source` if one was given.

`trust: untrusted` is a label for people and agents. Once accepted, such a note is found, ranked
and read like any other note; search results only carry the label along (see
[read-access.md](read-access.md#search)).
