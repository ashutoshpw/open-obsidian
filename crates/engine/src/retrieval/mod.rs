//! Ranked passage retrieval that honours memory metadata.
//!
//! A pure function over note text: it splits notes into passages by heading, leaves out what
//! the metadata or the caller hides, ranks the rest with BM25 and applies the character budget.

mod memory;
mod passages;
mod rank;
mod tokens;

use crate::reader::ReaderNote;
pub(crate) use memory::{is_excluded, is_private, unhidden_body};

/// What to search for and what to leave out.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SearchOptions {
    /// Largest number of passages returned.
    pub limit: usize,
    /// Largest total number of characters of passage text returned; `None` is unlimited.
    /// The heading line that opens a passage is part of its text and counts; citations and
    /// [`Passage::heading`] do not.
    pub budget: Option<usize>,
    /// Leave out notes whose `project` property names only other projects.
    pub project: Option<String>,
    /// Vault-relative files or folders to leave out, compared without regard to case.
    pub exclude: Vec<String>,
}

/// One ranked section of a note.
#[derive(Clone, Debug, PartialEq)]
pub struct Passage {
    /// Slash-separated vault-relative path.
    pub path: String,
    /// SHA-256 of the whole note the passage was taken from.
    pub revision_sha256: String,
    /// The heading that opens the passage; `None` for text before the first heading.
    pub heading: Option<String>,
    /// First line of `text` in the file, counted from one.
    pub line_start: usize,
    /// Last line of `text` in the file.
    pub line_end: usize,
    pub text: String,
    pub score: f64,
    /// True when the budget cut the passage short; read the file for the rest.
    pub clipped: bool,
    /// `Some("untrusted")` when the note's `trust` property says so, as a capture's does.
    pub trust: Option<&'static str>,
}

/// Passages found, and what the caller should know about the vault's metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct Ranked {
    /// Highest score first.
    pub passages: Vec<Passage>,
    pub warnings: Vec<String>,
}

/// Returns the best passages of `notes` for `query`.
///
/// Notes with `status: retired` or `status: archived`, notes with `visibility: private` and
/// notes named by another note's `supersedes` property are never returned. A `status` or
/// `visibility` value that cannot be read hides its note too. Notes that supersede each other
/// in a cycle stay, with a warning.
pub fn search_passages(notes: &[ReaderNote], query: &str, options: &SearchOptions) -> Ranked {
    let (visible, warnings) = memory::visible_notes(notes, options);
    let documents = visible.iter().flat_map(|note| passages::split(note));
    let mut ranked = rank::rank(documents.collect(), query);
    ranked.truncate(options.limit);
    Ranked {
        passages: match options.budget {
            Some(budget) => clip(ranked, budget),
            None => ranked,
        },
        warnings,
    }
}

/// Keeps passages in rank order while their text fits, cutting the first one that does not.
fn clip(passages: Vec<Passage>, budget: usize) -> Vec<Passage> {
    let mut remaining = budget;
    let mut kept = Vec::new();
    for mut passage in passages {
        let length = passage.text.chars().count();
        if length > remaining {
            let cut: String = passage.text.chars().take(remaining).collect();
            let cut = cut.trim_end();
            if !cut.is_empty() {
                passage.line_end = passage.line_start + cut.matches('\n').count();
                passage.text = cut.to_owned();
                passage.clipped = true;
                kept.push(passage);
            }
            break;
        }
        remaining -= length;
        kept.push(passage);
    }
    kept
}

#[cfg(test)]
mod tests;
