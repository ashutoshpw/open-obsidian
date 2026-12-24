# Proposed changes

An agent cannot write to the vault. It proposes a change, and the change lands only when you
accept it in the app.

## Proposing

`openobsidian-cli propose --vault "/path/to/vault" [--json]` reads one JSON request from
standard input. The MCP tool `propose` takes the same object as its arguments.

| `type` | Fields | Meaning |
| --- | --- | --- |
| `edit` | `title`, `changes`: list of `path`, `revision`, `content` | The whole new text of each note. Leave `revision` out to create a note. |
| `task` | `path`, `revision`, `line`, `evidence` | Check off the open `- [ ]` item on that line. |
| `receipt` | `title`, `path`, `content`, `evidence` | A new note recording what was done; the evidence paths are appended to it. |
| `capture` | `content`, `folder`, `source` | A new timestamped note marked untrusted; see [health-and-capture.md](health-and-capture.md). |

`revision` is the SHA-256 that `read --json` reports. `evidence` is a list of files in the vault;
they must exist, but nothing checks what they say.

- Only `.md` notes can be changed; renaming and deleting cannot be proposed.
- `.obsidian`, `.obsidian-*`, `.git` and `.trash` can never be targeted.
- A proposal holds at most 20 files and 8 MiB of current and new text. At most 100 proposals
  can wait at once.
- One request, whether given to `propose` or sent as an MCP message, is at most 16 MiB of JSON.
  An MCP message over that is refused under its own id.

## Where proposals are kept

In the app's per-vault data directory, outside the vault, under `proposals/`. The command finds
it from the `--vault` path the same way the app does from the folder you open, so name the vault
by the same path in both; a symbolic link to it counts as a different path.

The queue is an ordinary folder of your user account. It is not protected against other programs
running as you, which could write to the vault directly anyway.

Proposals with nothing left to decide are kept for review and undo, but only the newest 100 by
creation time. Older ones are removed when the next proposal is queued, and can no longer be
undone from the app; the vault's recovery history is unaffected.

Each record is a `<id>.json` file holding the old and new text of its notes. The app data
directory is `vaults/<24 hex digits>/` under `$XDG_CONFIG_HOME/OpenObsidian` or
`~/.config/OpenObsidian` on Linux, `~/Library/Application Support/OpenObsidian` on macOS and
`%APPDATA%\OpenObsidian` on Windows.

Removing recovery history at uninstall (`--uninstall-cleanup --remove-recovery-history`) also
removes the records with nothing left to decide. It keeps records with a change still waiting,
records it cannot read, and `*.tmp` files left by an interrupted save, which hold note text too.
To remove those, close the app and delete the `proposals` folder.

## Reviewing

Open **Proposed changes** in the app, then **Review** a file to see its diff, and **Accept** or
**Reject** it. Each file is decided on its own.

- Accepting is refused when the file changed since the change was proposed.
- If the app could not record a decision after writing the file, press the same button again:
  a file that already holds the result is only recorded, not written.
- **Undo** restores the earlier text, or moves a created note to the vault's `.trash`. It is
  refused when the file changed since. Folders created for a new note stay.
- Writes go through the same journal and recovery history as the app's other writes.
