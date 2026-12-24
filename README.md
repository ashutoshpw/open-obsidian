# OpenObsidian

OpenObsidian is an in-progress migration to a native Rust desktop application using egui/eframe. The Rust preview opens existing Obsidian vault folders in place; the full product migration and compatibility acceptance remain in progress. The earlier Electron implementation and its CI workflows are retained as behavioral references until their Rust replacements pass.

## Run the native preview

After obtaining the Rust preview executable from a successful GitHub Actions run, launch it normally to choose a vault folder, or pass an existing vault path directly:

```sh
openobsidian --open-vault "/path/to/Existing Vault"
```

The selected folder remains the authoritative vault. OpenObsidian stores its private per-vault data outside that folder.

## Agent access

`openobsidian-cli` lets a script or an AI agent work with a vault over the command line or MCP on
standard input and output. It never writes inside the vault: changes are proposed and land only
when you accept them in the app. It opens no network socket.

- [Search, read and MCP setup](docs/agents/read-access.md)
- [Session context, the agent skill and hooks](docs/agents/session-context.md)
- [Proposed changes and review](docs/agents/proposed-changes.md)
- [Vault health report and capture](docs/agents/health-and-capture.md)

## Local pre-commit checks

Run `.githooks/install.sh` once per clone. The tracked hooks in `.githooks/` run `cargo fmt --check` before each commit (plus Clippy with `OPENOBSIDIAN_PRECOMMIT_CLIPPY=1`) and `cargo fmt --check` plus `cargo clippy -- -D warnings` before each push, so formatting and lint failures surface before a CI batch starts. They skip silently when `cargo` is missing. These are convenience guards only; a local pass is never acceptance evidence.

## Migration validation

GitHub Actions is the only validation environment for the Rust migration. Run tests, builds, formatting checks, Clippy, fixture audits and runtime probes through the repository workflows. Do not substitute local test, build, lint, format or application-launch results for CI. Focused commits accumulate locally until a complete named milestone is ready; push once for that milestone, then wait for its exact-SHA CI batch to finish. Record workflow results and evidence under `.agents/tasks/2026-10-07/`.

The migration workflow retains the Electron quality and packaging jobs as reference checks while adding the Rust three-platform workspace matrix and migration-inventory validation. A green workflow validates only the checks it contains; unsupported or untested product workflows remain explicitly pending.
