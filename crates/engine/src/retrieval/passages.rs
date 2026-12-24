//! Splits a note into one passage per heading section.

use super::memory::Note;
use super::tokens::tokenize;
use crate::index::{atx_heading, is_closing_fence, opening_fence};

/// Weights of words that describe a passage without being its body text.
const TITLE_WEIGHT: usize = 2;
const HEADING_WEIGHT: usize = 1;
/// Longest heading kept in a citation, in characters.
const MAX_HEADING_CHARS: usize = 200;

/// A passage and the words it is ranked by.
pub(super) struct Document {
    pub path: String,
    pub revision_sha256: String,
    pub heading: Option<String>,
    pub line_start: usize,
    pub line_end: usize,
    pub text: String,
    pub terms: Vec<String>,
    pub untrusted: bool,
}

struct Section<'a> {
    /// Heading level; zero for the text before the first heading.
    level: u8,
    heading: Option<&'a str>,
    /// Zero-based index of the first line in the file.
    first: usize,
    lines: Vec<&'a str>,
}

/// Returns the passages of one note. A note without text still yields one, found by its title.
pub(super) fn split(note: &Note<'_>) -> Vec<Document> {
    let sections = sections(note);
    let name = note.source.path.rsplit('/').next().unwrap_or_default();
    let title = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let title_terms = tokenize(title);
    let mut ancestors: Vec<(u8, &str)> = Vec::new();
    let mut documents = Vec::new();
    for (position, section) in sections.iter().enumerate() {
        ancestors.retain(|(level, _)| *level < section.level);
        let parents: Vec<String> = ancestors
            .iter()
            .flat_map(|(_, heading)| tokenize(heading))
            .collect();
        if let Some(heading) = section.heading {
            ancestors.push((section.level, heading));
        }

        let body = &section.lines[usize::from(section.heading.is_some())..];
        // A bare heading that only introduces subsections lives on in their ancestors.
        let introduces = sections
            .get(position + 1)
            .is_some_and(|next| next.level > section.level);
        if introduces && body.iter().all(|line| line.trim().is_empty()) {
            continue;
        }
        let blank = |line: &&str| line.trim().is_empty();
        let Some(start) = section.lines.iter().position(|line| !blank(line)) else {
            continue;
        };
        let end = section
            .lines
            .iter()
            .rposition(|line| !blank(line))
            .unwrap_or(start);
        let text = section.lines[start..=end].join("\n");

        let mut terms = tokenize(&text);
        for _ in 0..TITLE_WEIGHT {
            terms.extend_from_slice(&title_terms);
        }
        for _ in 0..HEADING_WEIGHT {
            terms.extend(section.heading.into_iter().flat_map(tokenize));
        }
        terms.extend(parents);
        documents.push(Document {
            path: note.source.path.clone(),
            revision_sha256: note.source.revision_sha256.clone(),
            heading: section
                .heading
                .map(|heading| heading.chars().take(MAX_HEADING_CHARS).collect()),
            line_start: section.first + start + 1,
            line_end: section.first + end + 1,
            text,
            terms,
            untrusted: note.untrusted,
        });
    }
    if documents.is_empty() {
        documents.push(Document {
            path: note.source.path.clone(),
            revision_sha256: note.source.revision_sha256.clone(),
            heading: None,
            line_start: 1,
            line_end: 1,
            text: String::new(),
            terms: title_terms,
            untrusted: note.untrusted,
        });
    }
    // Names declared in frontmatter lead to the start of the note.
    if let Some(first) = documents.first_mut() {
        first
            .terms
            .extend(note.labels.iter().flat_map(|label| tokenize(label)));
    }
    documents
}

/// Cuts the body after the frontmatter at every ATX heading outside fenced code.
fn sections<'a>(note: &Note<'a>) -> Vec<Section<'a>> {
    let content = note.source.content.as_str();
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut sections = vec![Section {
        level: 0,
        heading: None,
        first: note.body_line,
        lines: Vec::new(),
    }];
    let mut fence = None;
    for (index, line) in content.split('\n').enumerate().skip(note.body_line) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some((marker, length)) = fence {
            if is_closing_fence(line, marker, length) {
                fence = None;
            }
        } else if let Some(opening) = opening_fence(line) {
            fence = Some(opening);
        } else if let Some((level, heading)) = atx_heading(line) {
            sections.push(Section {
                level,
                heading: Some(heading),
                first: index,
                lines: Vec::new(),
            });
        }
        if let Some(section) = sections.last_mut() {
            section.lines.push(line);
        }
    }
    sections
}
