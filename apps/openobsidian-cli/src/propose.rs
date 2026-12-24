//! `propose`: queues a change for the person to review in the app. The vault is only read; the
//! one file written is in the app-data directory the desktop app uses for this vault.

use openobsidian_engine::{
    DEFAULT_CAPTURE_FOLDER, EditRequest, ProposalQueue, ProposalRequest, VaultReader,
};
use openobsidian_platform::prepare_vault_app_data;
use serde_json::{Value, json};
use std::error::Error;
use std::path::Path;

/// Longest accepted request, on standard input or as an MCP message, in bytes. It leaves room
/// for JSON escaping of the text a proposal may hold.
pub const MAX_REQUEST_BYTES: u64 = 16 * 1024 * 1024;

/// Reads a request from its JSON form; the same object is the MCP tool's arguments.
pub fn request(value: &Value) -> Result<ProposalRequest, String> {
    let text = |value: &Value, key: &str| {
        value[key]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("{key} must be a string"))
    };
    let evidence = || {
        value["evidence"]
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| "evidence must be a list of vault paths".to_owned())
    };
    Ok(match value["type"].as_str() {
        Some("edit") => ProposalRequest::Edit {
            title: text(value, "title")?,
            changes: value["changes"]
                .as_array()
                .ok_or("changes must be a list")?
                .iter()
                .map(|change| {
                    Ok(EditRequest {
                        path: text(change, "path")?,
                        revision: match &change["revision"] {
                            Value::Null => None,
                            _ => Some(text(change, "revision")?),
                        },
                        content: text(change, "content")?,
                    })
                })
                .collect::<Result<_, String>>()?,
        },
        Some("task") => ProposalRequest::CompleteTask {
            path: text(value, "path")?,
            revision: text(value, "revision")?,
            line: value["line"]
                .as_u64()
                .and_then(|line| usize::try_from(line).ok())
                .ok_or("line must be a whole number")?,
            evidence: evidence()?,
        },
        Some("receipt") => ProposalRequest::Receipt {
            title: text(value, "title")?,
            path: text(value, "path")?,
            content: text(value, "content")?,
            evidence: evidence()?,
        },
        Some("capture") => {
            let optional = |key: &str| match &value[key] {
                Value::Null => Ok(None),
                _ => text(value, key).map(Some),
            };
            ProposalRequest::Capture {
                folder: optional("folder")?.unwrap_or_else(|| DEFAULT_CAPTURE_FOLDER.to_owned()),
                content: text(value, "content")?,
                source: optional("source")?,
            }
        }
        _ => return Err("type must be edit, task, receipt or capture".to_owned()),
    })
}

/// Queues a request and returns what was queued.
pub fn queue(
    reader: &VaultReader,
    vault: &Path,
    request: ProposalRequest,
) -> Result<Value, Box<dyn Error>> {
    // The same call, with the path as given, is how the app finds this vault's directory.
    let queue = ProposalQueue::new(prepare_vault_app_data(vault)?);
    let proposal = queue.propose(reader, request)?;
    let files: Vec<&str> = proposal
        .changes
        .iter()
        .map(|change| change.path.as_str())
        .collect();
    Ok(json!({
        "proposal": proposal.id,
        "files": files,
        "queue": queue.directory().display().to_string(),
        "status": "waiting for review in the OpenObsidian app; the vault is unchanged",
    }))
}
