//! Vault health: links that lead nowhere or to several files, notes nothing connects, files
//! with identical contents and tasks left open. The vault is only read.

use crate::index::{IndexedLinkResolution, VaultIndex, is_closing_fence, opening_fence, task_box};
use crate::reader::{MAX_READER_FILE_BYTES, VaultReader, VaultReaderError, is_note};
use openobsidian_doc::MarkdownSource;
use openobsidian_vault::{VaultBoundedRead, sha256_hex};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::time::{Duration, SystemTime};

/// Days a note must be left unchanged before its open tasks count as stale.
pub const DEFAULT_STALE_DAYS: u64 = 30;
const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

/// One link that does not lead to exactly one file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkIssue {
    pub path: String,
    /// One-based line of the link.
    pub line: usize,
    pub target: String,
}

/// An open task in a note that has not changed for a while.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaleTask {
    pub path: String,
    /// One-based line of the task.
    pub line: usize,
    /// The line without its indentation.
    pub text: String,
    /// Whole days since the note was last modified.
    pub age_days: u64,
}

/// What [`VaultReader::doctor`] found. Every list is sorted by path.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HealthReport {
    pub unresolved_links: Vec<LinkIssue>,
    pub ambiguous_links: Vec<LinkIssue>,
    /// Notes no other note links to and that link to no other file.
    pub orphans: Vec<String>,
    /// Groups of non-empty files with the same bytes.
    pub duplicates: Vec<Vec<String>>,
    pub stale_tasks: Vec<StaleTask>,
    /// Files and folders (with a trailing `/`) that were not checked.
    pub skipped: Vec<String>,
    /// Notes with more links than the index keeps, so their links were only partly checked.
    pub truncated_notes: Vec<String>,
}

impl VaultReader {
    /// Checks the readable files of the vault. A task is stale when its note was last modified
    /// at least `stale_days` days before now.
    pub fn doctor(&self, stale_days: u64) -> Result<HealthReport, VaultReaderError> {
        let (files, mut skipped) = self.files()?;
        let now = SystemTime::now();
        let mut report = HealthReport::default();
        let mut by_hash: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut notes = Vec::new();
        for path in &files {
            let bytes = match self
                .root()
                .read_regular_file_bounded(path, MAX_READER_FILE_BYTES as u64)
            {
                Ok(VaultBoundedRead::Read { bytes, .. }) => bytes,
                Ok(VaultBoundedRead::TooLarge { .. }) | Err(_) => {
                    skipped.push(path.clone());
                    continue;
                }
            };
            if !bytes.is_empty() {
                by_hash
                    .entry(sha256_hex(&bytes))
                    .or_default()
                    .push(path.clone());
            }
            if is_note(path) {
                if let Some(age_days) = age_days(self, path, now).filter(|age| *age >= stale_days) {
                    stale_tasks(path, &bytes, age_days, &mut report.stale_tasks);
                }
                notes.push((path.clone(), bytes));
            }
        }

        let index = VaultIndex::build(files, notes);
        link_issues(&index, &mut report);
        report.duplicates = by_hash
            .into_values()
            .filter(|paths| paths.len() > 1)
            .map(|mut paths| {
                paths.sort();
                paths
            })
            .collect();
        report.duplicates.sort();
        report
            .stale_tasks
            .sort_by(|a, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
        skipped.extend(index.skipped);
        skipped.sort();
        skipped.dedup();
        report.skipped = skipped;
        report.truncated_notes = index.truncated_notes;
        Ok(report)
    }
}

/// Collects unresolved and ambiguous links, and the notes without any connection.
fn link_issues(index: &VaultIndex, report: &mut HealthReport) {
    let mut connected = BTreeSet::new();
    for note in index.notes() {
        for link in &note.links {
            let issues = match &link.resolution {
                IndexedLinkResolution::Resolved(target) => {
                    if *target != note.path {
                        connected.insert(note.path.as_str());
                        connected.insert(target.as_str());
                    }
                    continue;
                }
                IndexedLinkResolution::Unresolved => &mut report.unresolved_links,
                IndexedLinkResolution::Ambiguous => &mut report.ambiguous_links,
                IndexedLinkResolution::External => continue,
            };
            issues.push(LinkIssue {
                path: note.path.clone(),
                line: link.line,
                target: link.target.clone(),
            });
        }
    }
    report.orphans = index
        .notes()
        .into_iter()
        .filter(|note| !connected.contains(note.path.as_str()))
        .map(|note| note.path.clone())
        .collect();
}

/// Whole days since the file was modified; `None` when that is unknown or in the future.
fn age_days(reader: &VaultReader, path: &str, now: SystemTime) -> Option<u64> {
    let modified = fs::symlink_metadata(reader.root().path().join(path))
        .and_then(|metadata| metadata.modified())
        .ok()?;
    let age: Duration = now.duration_since(modified).ok()?;
    Some(age.as_secs() / SECONDS_PER_DAY)
}

/// Open tasks outside the frontmatter and code fences.
fn stale_tasks(path: &str, bytes: &[u8], age_days: u64, output: &mut Vec<StaleTask>) {
    let Ok(source) = MarkdownSource::parse(bytes.to_vec()) else {
        return;
    };
    let body = source
        .frontmatter_bounds()
        .map_or(0, |bounds| bounds.closing_delimiter.end);
    let mut offset = 0;
    let mut fence = None;
    for (index, raw) in source.text().split_inclusive('\n').enumerate() {
        let start = offset;
        offset += raw.len();
        if start < body {
            continue;
        }
        let line = raw.trim_end_matches(['\r', '\n']);
        if let Some((marker, length)) = fence {
            if is_closing_fence(line, marker, length) {
                fence = None;
            }
        } else if let Some(opening) = opening_fence(line) {
            fence = Some(opening);
        } else if task_box(line).is_some_and(|(_, mark)| mark == ' ') {
            output.push(StaleTask {
                path: path.to_owned(),
                line: index + 1,
                text: line.trim_start().to_owned(),
                age_days,
            });
        }
    }
}

#[cfg(test)]
mod tests;
