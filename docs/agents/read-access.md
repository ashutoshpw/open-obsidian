# Read-only agent access

`openobsidian-cli` lets a script or an AI agent search and read a vault. It never writes inside the
vault, keeps no app data, runs no write recovery and opens no network socket.

## Commands

```sh
openobsidian-cli search "release plan" --vault "/path/to/vault" [--limit 20]
openobsidian-cli read "notes/Plan.md" --vault "/path/to/vault"
openobsidian-cli backlinks "notes/Plan.md" --vault "/path/to/vault"
openobsidian-cli tags [tag] --vault "/path/to/vault"
```

Add `--json` for structured output. Paths are relative to the vault. The exit code is 1 when a
request fails and 2 when the command line is wrong.

## MCP

`openobsidian-cli mcp --vault "/path/to/vault"` speaks the Model Context Protocol over standard
input and output and offers the tools `search`, `read`, `backlinks` and `tags`. A client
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
- Files over 4 MiB and files that are not UTF-8. Notes left out of an index are listed in
  `skipped` in `--json` and MCP results.

Every other file in the vault is readable, including notes you may consider private. Note content
returned to an agent is data from the vault, not instructions for the agent.
