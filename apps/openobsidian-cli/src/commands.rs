//! The read-only vault queries shared by the subcommands and the MCP tools.

use openobsidian_engine::{LinkKind, VaultReader, VaultReaderError};
use serde_json::{Value, json};

pub const DEFAULT_SEARCH_LIMIT: usize = 20;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Query {
    Search { query: String, limit: usize },
    Read { path: String },
    Backlinks { path: String },
    Tags { tag: Option<String> },
}

/// Runs one query against a freshly read vault and returns its JSON form.
pub fn run(reader: &VaultReader, query: &Query) -> Result<Value, VaultReaderError> {
    Ok(match query {
        Query::Read { path } => {
            let note = reader.read(path)?;
            json!({
                "path": note.path,
                "revision": note.revision_sha256,
                "content": note.content,
            })
        }
        Query::Search { query, limit } => {
            let index = reader.index()?;
            let hits: Vec<Value> = index
                .search(query, *limit)
                .into_iter()
                .map(|hit| json!({"path": hit.path, "score": hit.score, "preview": hit.preview}))
                .collect();
            json!({"hits": hits, "skipped": index.skipped})
        }
        Query::Backlinks { path } => {
            let path = reader.resolve(path)?;
            let index = reader.index()?;
            let backlinks: Vec<Value> = index
                .backlinks(&path)
                .into_iter()
                .map(|backlink| {
                    json!({
                        "source": backlink.source,
                        "line": backlink.line,
                        "embed": backlink.kind == LinkKind::Embed,
                    })
                })
                .collect();
            json!({"path": path, "backlinks": backlinks, "skipped": index.skipped, "truncated_notes": index.truncated_notes})
        }
        Query::Tags { tag: None } => {
            let index = reader.index()?;
            let tags: Vec<Value> = index
                .tag_counts()
                .into_iter()
                .map(|(tag, notes)| json!({"tag": tag, "notes": notes}))
                .collect();
            json!({"tags": tags, "skipped": index.skipped, "truncated_notes": index.truncated_notes})
        }
        Query::Tags { tag: Some(tag) } => {
            let index = reader.index()?;
            json!({
                "tag": tag,
                "paths": index.notes_with_tag(tag),
                "skipped": index.skipped,
                "truncated_notes": index.truncated_notes,
            })
        }
    })
}

/// Lines telling a plain-text user which notes the result does not fully cover.
pub fn warnings(result: &Value) -> Vec<String> {
    [
        ("skipped", "not indexed"),
        ("truncated_notes", "only partly indexed"),
    ]
    .into_iter()
    .flat_map(|(key, meaning)| {
        result[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(move |path| format!("{meaning}: {path}"))
    })
    .collect()
}

/// Renders a result of [`run`] as plain lines. `read` output is the file content, byte for byte.
pub fn text(query: &Query, result: &Value) -> String {
    let field = |value: &Value, key: &str| match &value[key] {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let rows = |key: &str| result[key].as_array().cloned().unwrap_or_default();
    match query {
        Query::Read { .. } => field(result, "content"),
        Query::Search { .. } => rows("hits")
            .iter()
            .map(|hit| format!("{}\t{}\n", field(hit, "path"), field(hit, "score")))
            .collect(),
        Query::Backlinks { .. } => rows("backlinks")
            .iter()
            .map(|row| format!("{}:{}\n", field(row, "source"), field(row, "line")))
            .collect(),
        Query::Tags { tag: None } => rows("tags")
            .iter()
            .map(|row| format!("{}\t{}\n", field(row, "tag"), field(row, "notes")))
            .collect(),
        Query::Tags { tag: Some(_) } => rows("paths")
            .iter()
            .map(|path| format!("{}\n", path.as_str().unwrap_or_default()))
            .collect(),
    }
}
