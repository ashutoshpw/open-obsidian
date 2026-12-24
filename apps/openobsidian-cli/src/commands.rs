//! The read-only vault queries shared by the subcommands and the MCP tools.

use openobsidian_engine::{
    CONTEXT_NOTICE, ContextOptions, HealthReport, LinkIssue, LinkKind, SearchOptions, VaultReader,
    VaultReaderError,
};
use serde_json::{Value, json};

pub const DEFAULT_SEARCH_LIMIT: usize = 20;
/// Characters of passage text a search returns unless told otherwise.
pub const DEFAULT_SEARCH_BUDGET: usize = 8000;
/// Characters of note text a context returns unless told otherwise.
pub const DEFAULT_CONTEXT_BUDGET: usize = 8000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Query {
    Search {
        query: String,
        options: SearchOptions,
    },
    Context {
        options: ContextOptions,
    },
    Read {
        path: String,
    },
    Doctor {
        stale_days: u64,
    },
    Backlinks {
        path: String,
    },
    Tags {
        tag: Option<String>,
    },
}

/// Runs one query against a freshly read vault and returns its JSON form.
pub fn run(reader: &VaultReader, query: &Query) -> Result<Value, VaultReaderError> {
    Ok(match query {
        Query::Context { options } => {
            let context = reader.context(options)?;
            let sections: Vec<Value> = context
                .sections
                .into_iter()
                .map(|section| {
                    json!({
                        "name": section.name,
                        "path": section.path,
                        "revision": section.revision_sha256,
                        "clipped": section.clipped,
                        "unavailable": section.unavailable,
                        "text": section.text,
                    })
                })
                .collect();
            json!({"notice": CONTEXT_NOTICE, "sections": sections, "warnings": context.warnings})
        }
        Query::Read { path } => {
            let note = reader.read(path)?;
            json!({
                "path": note.path,
                "revision": note.revision_sha256,
                "content": note.content,
            })
        }
        Query::Doctor { stale_days } => health(reader.doctor(*stale_days)?),
        Query::Search { query, options } => {
            let search = reader.search(query, options)?;
            let hits: Vec<Value> = search
                .passages
                .into_iter()
                .map(|passage| {
                    json!({
                        "path": passage.path,
                        "revision": passage.revision_sha256,
                        "heading": passage.heading,
                        "line_start": passage.line_start,
                        "line_end": passage.line_end,
                        "score": passage.score,
                        "clipped": passage.clipped,
                        "trust": passage.trust,
                        "text": passage.text,
                    })
                })
                .collect();
            json!({"hits": hits, "skipped": search.skipped, "warnings": search.warnings})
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

fn health(report: HealthReport) -> Value {
    let links = |issues: Vec<LinkIssue>| {
        issues
            .into_iter()
            .map(|issue| json!({"path": issue.path, "line": issue.line, "target": issue.target}))
            .collect::<Vec<_>>()
    };
    let tasks: Vec<Value> = report
        .stale_tasks
        .into_iter()
        .map(|task| {
            json!({
                "path": task.path,
                "line": task.line,
                "text": task.text,
                "age_days": task.age_days,
            })
        })
        .collect();
    json!({
        "unresolved_links": links(report.unresolved_links),
        "ambiguous_links": links(report.ambiguous_links),
        "orphans": report.orphans,
        "duplicates": report.duplicates,
        "stale_tasks": tasks,
        "skipped": report.skipped,
        "truncated_notes": report.truncated_notes,
    })
}

/// One line per finding.
fn health_text(result: &Value) -> String {
    let rows = |key: &str| result[key].as_array().into_iter().flatten();
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let mut lines = Vec::new();
    for (key, label) in [
        ("unresolved_links", "unresolved link"),
        ("ambiguous_links", "ambiguous link"),
    ] {
        lines.extend(rows(key).map(|row| {
            format!(
                "{label}: {}:{} {}",
                text(&row["path"]),
                row["line"],
                text(&row["target"])
            )
        }));
    }
    lines.extend(rows("orphans").map(|path| format!("orphan: {}", text(path))));
    lines.extend(rows("duplicates").map(|group| {
        let paths: Vec<String> = group.as_array().into_iter().flatten().map(text).collect();
        format!("identical: {}", paths.join(", "))
    }));
    lines.extend(rows("stale_tasks").map(|row| {
        format!(
            "stale task ({} days): {}:{} {}",
            row["age_days"],
            text(&row["path"]),
            row["line"],
            text(&row["text"])
        )
    }));
    // Note text stays on its own line, so it cannot pose as another finding.
    lines
        .iter()
        .map(|line| line.replace(['\n', '\r'], " ") + "\n")
        .collect()
}

/// A citation line followed by the passage, indented so note text cannot pose as a citation.
fn passage_text(hit: &Value) -> String {
    let clipped = if hit["clipped"] == true {
        " (clipped)"
    } else {
        ""
    };
    let trust = if hit["trust"] == "untrusted" {
        " (untrusted)"
    } else {
        ""
    };
    let mut output = format!(
        "{}:{}-{}{clipped}{trust}\n",
        hit["path"].as_str().unwrap_or_default(),
        hit["line_start"],
        hit["line_end"],
    );
    push_indented(&mut output, hit["text"].as_str().unwrap_or_default());
    output
}

/// Note text is indented so it cannot pose as a label of the output around it.
fn push_indented(output: &mut String, text: &str) {
    // A lone carriage return would return the cursor to the unindented column.
    for line in text.split(['\n', '\r']) {
        output.push_str("  ");
        output.push_str(line);
        output.push('\n');
    }
}

/// A labelled block for one section of the context.
fn section_text(section: &Value) -> String {
    let path = section["path"].as_str().unwrap_or_default();
    let mut output = format!(
        "\n## {} ({path})\n",
        section["name"].as_str().unwrap_or_default()
    );
    let text = section["text"].as_str().unwrap_or_default();
    let clipped = section["clipped"] == true;
    if let Some(reason) = section["unavailable"].as_str() {
        // The reason may quote a path; keep it on the label's own line.
        output.push_str(&format!(
            "[not shown: {}]\n",
            reason.replace(['\n', '\r'], " ")
        ));
    } else if !text.is_empty() {
        push_indented(&mut output, text);
    } else if !clipped {
        output.push_str("(empty)\n");
    }
    if clipped {
        output.push_str(&format!("[clipped: read {path} for the rest]\n"));
    }
    output
}

/// Lines telling a plain-text user what the result does not fully cover or could not resolve.
pub fn warnings(result: &Value) -> Vec<String> {
    [
        ("skipped", "not indexed"),
        ("truncated_notes", "only partly indexed"),
    ]
    .into_iter()
    .flat_map(|(key, meaning)| strings(&result[key]).map(move |path| format!("{meaning}: {path}")))
    .chain(strings(&result["warnings"]).map(str::to_owned))
    .collect()
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// Renders a result of [`run`] as plain lines. `read` output is the file content, byte for byte.
pub fn text(query: &Query, result: &Value) -> String {
    let field = |value: &Value, key: &str| match &value[key] {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let rows = |key: &str| result[key].as_array().cloned().unwrap_or_default();
    match query {
        Query::Context { .. } => {
            let sections: String = rows("sections").iter().map(section_text).collect();
            format!("{CONTEXT_NOTICE}\n{sections}")
        }
        Query::Read { .. } => field(result, "content"),
        Query::Doctor { .. } => health_text(result),
        Query::Search { .. } => rows("hits").iter().map(passage_text).collect(),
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
