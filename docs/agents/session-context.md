# Session context and handoff

An agent resumes from three ordinary notes in one vault folder, `agent` by default:

| Note | Content |
| --- | --- |
| `agent/rules.md` | Preferences and working rules |
| `agent/threads.md` | Open work, for example `- [ ]` tasks; checked tasks are left out |
| `agent/handoff.md` | Where the last session stopped |

All three are optional. The names are case-sensitive on case-sensitive filesystems.

```sh
openobsidian-cli context --vault "/path/to/vault" [--folder agent] [--budget 8000] [--json]
```

The MCP tool `context` takes the same `folder` and `budget`.

- A missing note or folder gives an empty section.
- Frontmatter is not printed. A note with `status: retired`, `status: archived`, or a `status`
  value that cannot be read, gives an empty section and a warning. A
  [private note](read-access.md#private-notes) looks like a missing one. `supersedes` is not
  applied here: the three notes are read by name.
- `--budget` is the most characters of note text (default 8000). Labels, paths and markers are
  not counted. Short sections leave their share to longer ones. A shortened section is marked
  with the path to read.
- Note text is indented under a label, after a notice that it is data and not instructions. The
  notice does not make hostile note text safe; keep these notes under your own control.

Plain output says `[not shown: <reason>]` under a note that exists but is not shown.

Nothing is written. An agent can [propose](proposed-changes.md) a new handoff for you to accept
in the app.

## Skill

Copy [`skills/openobsidian/SKILL.md`](skills/openobsidian/SKILL.md) to
`~/.claude/skills/openobsidian/SKILL.md` for Claude Code, or `~/.codex/skills/openobsidian/SKILL.md`
for Codex.

## Session hooks

A hook can put the context into every new session. Both snippets need `openobsidian-cli` on the
`PATH` and `OPENOBSIDIAN_VAULT` set to the vault folder.

- Claude Code: merge [`hooks/claude-code-settings.json`](hooks/claude-code-settings.json) into
  `~/.claude/settings.json`. Claude Code truncates hook output beyond 10,000 characters, so the
  snippet uses `--budget 6000`.
- Codex: merge [`hooks/codex-hooks.json`](hooks/codex-hooks.json) into `~/.codex/hooks.json`,
  then run `/hooks` in Codex to review and trust it.
