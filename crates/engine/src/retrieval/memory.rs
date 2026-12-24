//! Memory metadata read from frontmatter, and which notes it hides.

use super::SearchOptions;
use crate::reader::ReaderNote;
use openobsidian_doc::{MarkdownSource, YamlValue};
use std::collections::HashSet;

/// A note with the frontmatter facts retrieval uses.
pub(super) struct Note<'a> {
    pub source: &'a ReaderNote,
    /// Zero-based index of the first line after the frontmatter.
    pub body_line: usize,
    /// `title`, `aliases` and `tags` values.
    pub labels: Vec<String>,
    retired: bool,
    private: bool,
    projects: Vec<String>,
    supersedes: Vec<String>,
}

/// Returns the notes a search may return.
pub(super) fn visible_notes<'a>(
    sources: &'a [ReaderNote],
    options: &SearchOptions,
) -> Vec<Note<'a>> {
    let notes: Vec<Note<'a>> = sources.iter().map(parse).collect();
    // Every note counts here: a replacement that is itself hidden still replaces.
    let superseded = superseded_paths(&notes);
    let project = options.project.as_deref().map(str::to_lowercase);
    notes
        .into_iter()
        .filter(|note| {
            !note.retired
                && !note.private
                && !superseded.contains(&note.source.path)
                && !is_excluded(&note.source.path, &options.exclude)
                && project
                    .as_ref()
                    .is_none_or(|wanted| note.projects.is_empty() || note.projects.contains(wanted))
        })
        .collect()
}

/// True when `path` is one of the excluded files or lies in one of the excluded folders.
pub(crate) fn is_excluded(path: &str, exclude: &[String]) -> bool {
    let path = path.to_lowercase();
    exclude.iter().any(|entry| {
        let entry = entry.replace('\\', "/").to_lowercase();
        let entry = entry.strip_prefix("./").unwrap_or(&entry).trim_matches('/');
        !entry.is_empty()
            && path
                .strip_prefix(entry)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

fn parse(source: &ReaderNote) -> Note<'_> {
    let mut note = Note {
        source,
        body_line: 0,
        labels: Vec::new(),
        retired: false,
        private: false,
        projects: Vec::new(),
        supersedes: Vec::new(),
    };
    let Ok(markdown) = MarkdownSource::parse(source.content.as_bytes().to_vec()) else {
        return note;
    };
    let Some(bounds) = markdown.frontmatter_bounds() else {
        return note;
    };
    let before_body = markdown
        .as_bytes()
        .get(..bounds.closing_delimiter.end)
        .unwrap_or_default();
    note.body_line = before_body.iter().filter(|byte| **byte == b'\n').count() + 1;

    // The source spans still show the value when the YAML projection cannot, so a private
    // marker in an unsupported form hides the note rather than exposing it.
    note.private = markdown.frontmatter_properties().iter().any(|property| {
        property.key.eq_ignore_ascii_case("visibility")
            && source
                .content
                .get(property.value_span.start..property.value_span.end)
                .is_some_and(|value| value.to_lowercase().contains("private"))
    });
    for entry in markdown.parse_frontmatter_yaml().entries {
        let mut values = Vec::new();
        strings(&entry.value, &mut values);
        let has = |wanted: &[&str]| {
            values
                .iter()
                .any(|value| wanted.contains(&value.trim().to_lowercase().as_str()))
        };
        match entry.key.to_lowercase().as_str() {
            "status" => note.retired |= has(&["retired", "archived"]),
            "visibility" => note.private |= has(&["private"]),
            "project" => note
                .projects
                .extend(values.iter().map(|value| value.trim().to_lowercase())),
            "supersedes" => note.supersedes.extend(values),
            "title" | "aliases" | "tags" => note.labels.extend(values),
            _ => {}
        }
    }
    note
}

/// Collects the text of a value, flattening lists (`[[Note]]` unquoted is a nested list).
fn strings(value: &YamlValue, output: &mut Vec<String>) {
    match value {
        YamlValue::String(text) | YamlValue::Number(text) | YamlValue::Unsupported(text) => {
            output.push(text.clone());
        }
        YamlValue::Sequence(items) => items.iter().for_each(|item| strings(item, output)),
        YamlValue::Null | YamlValue::Boolean(_) | YamlValue::Mapping(_) => {}
    }
}

/// Resolves every `supersedes` value to the notes it names. A value is a path or a note name,
/// optionally written as a link. A name shared by several notes only counts for the one in the
/// same folder.
fn superseded_paths(notes: &[Note<'_>]) -> HashSet<String> {
    let mut superseded = HashSet::new();
    for note in notes {
        let own = note.source.path.as_str();
        let folder = own.rsplit_once('/').map_or("", |(folder, _)| folder);
        for value in &note.supersedes {
            let target = value.trim().trim_start_matches('[').trim_end_matches(']');
            let target = target.split(['|', '#']).next().unwrap_or_default().trim();
            if target.is_empty() {
                continue;
            }
            let with_extension = if target.to_lowercase().ends_with(".md") {
                target.to_owned()
            } else {
                format!("{target}.md")
            };
            let sibling = if folder.is_empty() {
                with_extension.clone()
            } else {
                format!("{folder}/{with_extension}")
            };
            let paths = || notes.iter().map(|other| other.source.path.as_str());
            let found = paths()
                .find(|path| *path == with_extension)
                .or_else(|| paths().find(|path| *path == sibling))
                .or_else(|| {
                    let suffix = format!("/{with_extension}");
                    let mut named = paths().filter(|path| path.ends_with(&suffix));
                    named.next().filter(|_| named.next().is_none())
                });
            if let Some(path) = found
                && path != own
            {
                superseded.insert(path.to_owned());
            }
        }
    }
    superseded
}
