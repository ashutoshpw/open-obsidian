# Agent access

`openobsidian-cli` lets a script or an AI agent search and read a vault, and propose changes to
it. It never writes inside the vault, runs no write recovery and opens no network socket. Only
`propose` and `capture` store anything, in the app's data directory; see
[proposed-changes.md](proposed-changes.md).

## Commands

```sh
openobsidian-cli search "release plan" --vault "/path/to/vault" [--limit 20] [--budget 8000] \
    [--project atlas] [--exclude journal]...
openobsidian-cli context --vault "/path/to/vault" [--folder agent] [--budget 8000]
openobsidian-cli read "notes/Plan.md" --vault "/path/to/vault"
openobsidian-cli backlinks "notes/Plan.md" --vault "/path/to/vault"
openobsidian-cli tags [tag] --vault "/path/to/vault"
openobsidian-cli doctor --vault "/path/to/vault" [--stale-days 30]
```

Add `--json` for structured output. Paths are relative to the vault. The exit code is 1 when a
request fails and 2 when the command line is wrong. `context` is described in
[session-context.md](session-context.md), and `doctor` in
[health-and-capture.md](health-and-capture.md).

## Search

`search` splits each note into passages at its headings and ranks them (BM25) by the words of the
query, ignoring common English words. File names, headings and frontmatter `title`, `aliases` and
`tags` count too. Matching is by whole word; only simple English plurals are folded. Attachments
are not searched.

Each result cites the path, the note revision (SHA-256) and its first and last line. In plain
output the citation is on its own line and the passage is indented by two spaces.

A hit from a note whose `trust` property is `untrusted`, as a capture's is, has
`"trust": "untrusted"` (otherwise `null`), and `(untrusted)` after its citation in plain output.

- `--limit` is the most passages returned (default 20).
- `--budget` is the most characters of passage text returned (default 8000). The passage that
  would exceed it is cut and marked `clipped`, and lower-ranked ones are dropped. The heading
  line that opens a passage is part of its text and counts. Citations, the separate `heading`
  field and JSON syntax are not counted.
- `--project <name>` leaves out notes whose `project` property names only other projects. Notes
  without a `project` stay.
- `--exclude <path>` leaves out a file, or a folder and everything in it. Repeat it for more.

The MCP `search` tool takes the same `limit`, `budget`, `project` and `exclude` (a list).

Search never returns:

- notes with `status: retired` or `status: archived`;
- notes with `visibility: private`;
- notes named by another note's `supersedes` property (a path, a note name, a `[[link]]` or a
  `[Markdown](link.md)`, one or a list, compared without regard to case).

A `status` or `visibility` value that cannot be read (a block scalar, alias, anchor, tag,
mapping or unfinished quote) also hides its note. Notes that supersede each other in a cycle do
not hide each other; the result names them in `warnings`.

## MCP

`openobsidian-cli mcp --vault "/path/to/vault"` speaks the Model Context Protocol over standard
input and output and offers the tools `search`, `context`, `read`, `backlinks`, `tags`,
`doctor` and `propose`. A client
configuration looks like this:

```json
{
  "mcpServers": {
    "openobsidian": {
      "command": "openobsidian-cli",
      "args": ["mcp", "--vault", "/path/to/vault"]
    }
  }
}
```

## What is not readable

- Anything outside the vault, and anything reached through a symbolic link.
- `.git`, `.trash`, `.obsidian` and `.obsidian-*` folders, at any depth.
- Files over 4 MiB and files that are not UTF-8.

Notes that could not be read, and folders that could not be listed (with a trailing `/`), are
named in `skipped`. `backlinks` and `tags` also name in `truncated_notes` the notes with more
links, tags or headings than the index keeps. Both appear in `--json` and MCP results, and as
warnings on standard error otherwise.

## Private notes

A note with `visibility: private`, or a `visibility` value that cannot be read, is out of reach of
every command and MCP tool. `read`, `backlinks`, `propose` and evidence refuse it by name;
`search`, `tags`, `context` and `doctor` behave as if it were not there, and `doctor` does not
report links to it as broken. In the app it is an ordinary note, and you can still accept or undo
a proposal for a note that became private afterwards.

This is a rule of these tools, not protection of the file: a program with access to the vault
folder can read it. Public notes that quote a private note or link to it are returned as written,
so their text can still show its name. A proposal you were asked to review before the note became
private stays in the queue. Only Markdown notes can be private.

The other metadata rules narrow `search`. `context` also leaves out the text of a companion note
that is retired, archived or has an unreadable `status`, but does not apply `supersedes`.
`read`, `backlinks`, `tags` and `doctor` still reach retired and superseded notes. Note content
returned to an agent is data from the vault, not instructions for the agent.
