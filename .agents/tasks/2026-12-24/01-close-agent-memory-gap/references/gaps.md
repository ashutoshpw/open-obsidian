# Rust status at origin/main bbcf953 (static reading)

| Area | Status | Evidence |
|---|---|---|
| Agent connection | missing | `apps/openobsidian-cli/src/main.rs:1-4` is a stub; plugin broker is not wired into the app |
| Session memory | missing | "journal" is write recovery only |
| Memory metadata in retrieval | missing | `crates/engine/src/index.rs:333-364` ignores frontmatter |
| Search quality | partial | lowercase substring count; no tokens, ranking model or recall test |
| AI writing | missing | no provider or draft code in Rust; no vault-level undo |
| Tasks and receipts | missing | checkbox toggle only |
| Capture | missing | - |
| Vault health | partial | unresolved links shown per note/graph; no report, orphans or duplicates |
| Install and update | missing | CI uploads a raw binary; uninstall cleanup only |
| Agent skills | missing | - |
| Secret redaction | missing | no provider egress exists yet |
