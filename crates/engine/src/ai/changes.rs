//! Proposed changes: stored in the app-data directory, applied only when a person accepts them.
//!
//! [`ProposalQueue::propose`] reads the vault and writes one file in app data; the vault is not
//! touched. [`ProposalQueue::apply`] and [`ProposalQueue::undo`] write through [`VaultSession`],
//! so they are revision-checked and journalled, and refuse a file that changed in the meantime.

use crate::VaultSession;
use crate::index::{is_closing_fence, opening_fence, task_box};
use crate::reader::{MAX_READER_FILE_BYTES, VaultReader, VaultReaderError};
use openobsidian_vault::{VaultError, VaultWriteRequest, sha256_hex};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Most files one proposal may change.
pub const MAX_PROPOSAL_FILES: usize = 20;
/// Most bytes of current and proposed text one proposal may hold.
pub const MAX_PROPOSAL_BYTES: usize = 8 * 1024 * 1024;
/// Most proposals with undecided changes a queue accepts.
pub const MAX_PENDING_PROPOSALS: usize = 100;
/// Most fully decided proposals a queue keeps; older ones, and their undo, are removed when
/// a new proposal is queued.
pub const MAX_DECIDED_PROPOSALS: usize = 100;
/// JSON escaping can grow text at most sixfold.
const MAX_PROPOSAL_FILE_BYTES: u64 = 6 * MAX_PROPOSAL_BYTES as u64 + 1024 * 1024;
const MAX_TITLE_CHARS: usize = 200;
const MAX_SOURCE_CHARS: usize = 200;
/// Folder captured notes are proposed in unless the caller names another.
pub const DEFAULT_CAPTURE_FOLDER: &str = "inbox";

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// Why a proposal could not be made, shown, applied or undone.
#[derive(Debug, thiserror::Error)]
pub enum ProposalError {
    #[error("invalid proposal: {0}")]
    Invalid(String),
    #[error("{0} changed since it was last read; nothing was written")]
    Stale(String),
    #[error(transparent)]
    Read(#[from] VaultReaderError),
    #[error(transparent)]
    Vault(#[from] VaultError),
    #[error("proposal storage failed: {0}")]
    Storage(#[from] io::Error),
}

fn invalid(reason: impl Into<String>) -> ProposalError {
    ProposalError::Invalid(reason.into())
}

/// What a client asks for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProposalRequest {
    /// New contents for existing or new notes.
    Edit {
        title: String,
        changes: Vec<EditRequest>,
    },
    /// Check off one open task, backed by evidence.
    CompleteTask {
        path: String,
        /// Revision the client read.
        revision: String,
        /// One-based line of the `- [ ]` item.
        line: usize,
        evidence: Vec<String>,
    },
    /// A new note recording what was done, backed by evidence.
    Receipt {
        title: String,
        path: String,
        content: String,
        evidence: Vec<String>,
    },
    /// A new timestamped note holding text from outside the vault, marked untrusted.
    Capture {
        /// Vault folder of the new note; empty is the vault root.
        folder: String,
        content: String,
        /// Where the text came from, as the client tells it.
        source: Option<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditRequest {
    pub path: String,
    /// Revision the client read; `None` creates a note that must not exist.
    pub revision: Option<String>,
    /// The whole new text of the note.
    pub content: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProposalKind {
    Edit,
    Task,
    Receipt,
    Capture,
}

impl ProposalKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Task => "task",
            Self::Receipt => "receipt",
            Self::Capture => "capture",
        }
    }
}

/// Where one file change stands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChangeState {
    Pending,
    Rejected,
    /// Written to the vault, leaving the file at this revision.
    Applied {
        revision: String,
    },
    Undone,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProposedChange {
    /// Slash-separated vault-relative path of a Markdown note.
    pub path: String,
    /// Revision the change was proposed against; `None` for a new note.
    pub base_revision: Option<String>,
    /// Text at `base_revision`, kept for the diff and for undo.
    pub base_content: String,
    pub content: String,
    pub state: ChangeState,
}

impl ProposedChange {
    /// True when the file, at revision `current` (`None` when absent), is neither what the next
    /// decision expects nor what that decision would leave, so it would be refused.
    pub fn conflicts_with(&self, current: Option<&str>) -> bool {
        let base = self.base_revision.as_deref();
        match &self.state {
            ChangeState::Applied { revision } => {
                current != Some(revision.as_str()) && current != base
            }
            _ => current != base && current != Some(sha256_hex(self.content.as_bytes()).as_str()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Proposal {
    pub id: String,
    pub kind: ProposalKind,
    pub title: String,
    pub created_unix_ms: u64,
    /// Vault files that back a task completion or receipt.
    pub evidence: Vec<String>,
    pub changes: Vec<ProposedChange>,
}

impl Proposal {
    /// True while any change awaits a decision.
    pub fn is_pending(&self) -> bool {
        self.changes
            .iter()
            .any(|change| change.state == ChangeState::Pending)
    }
}

/// The queued proposals, newest first, and the queue files that could not be read.
#[derive(Debug, Default)]
pub struct ProposalList {
    pub proposals: Vec<Proposal>,
    pub unreadable: Vec<String>,
}

/// The proposals of one vault.
#[derive(Clone, Debug)]
pub struct ProposalQueue {
    directory: PathBuf,
}

impl ProposalQueue {
    /// A queue under the vault's app-data directory. Nothing is created until a proposal is.
    pub fn new(app_data_root: impl AsRef<Path>) -> Self {
        Self {
            directory: app_data_root.as_ref().join("proposals"),
        }
    }

    /// Where the queue files are.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Checks a request against the vault and queues it. The vault is only read.
    pub fn propose(
        &self,
        reader: &VaultReader,
        request: ProposalRequest,
    ) -> Result<Proposal, ProposalError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let created_unix_ms = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
        let (kind, title, evidence, changes) = match request {
            ProposalRequest::Edit { title, changes } => {
                let changes = changes
                    .into_iter()
                    .map(|change| edit(reader, change))
                    .collect::<Result<Vec<_>, _>>()?;
                (ProposalKind::Edit, title, Vec::new(), changes)
            }
            ProposalRequest::CompleteTask {
                path,
                revision,
                line,
                evidence,
            } => {
                let evidence = checked_evidence(reader, &evidence)?;
                let path = note_path(&path)?;
                let note = reader.read(&path)?;
                let content = complete_task(&note.content, line)?;
                let change = edit(
                    reader,
                    EditRequest {
                        path,
                        revision: Some(revision),
                        content,
                    },
                )?;
                let title = format!("Complete task at {}:{line}", change.path);
                (ProposalKind::Task, title, evidence, vec![change])
            }
            ProposalRequest::Receipt {
                title,
                path,
                content,
                evidence,
            } => {
                let evidence = checked_evidence(reader, &evidence)?;
                let list: String = evidence.iter().map(|path| format!("- {path}\n")).collect();
                let content = format!("{}\n\n## Evidence\n\n{list}", content.trim_end());
                let change = edit(
                    reader,
                    EditRequest {
                        path,
                        revision: None,
                        content,
                    },
                )?;
                (ProposalKind::Receipt, title, evidence, vec![change])
            }
            ProposalRequest::Capture {
                folder,
                content,
                source,
            } => {
                let change = edit(
                    reader,
                    capture(&folder, &content, source.as_deref(), created_unix_ms)?,
                )?;
                let title = format!("Capture {}", change.path);
                (ProposalKind::Capture, title, Vec::new(), vec![change])
            }
        };

        let title = title.trim().to_owned();
        if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS {
            return Err(invalid(format!(
                "a title of 1 to {MAX_TITLE_CHARS} characters is required"
            )));
        }
        if changes.is_empty() || changes.len() > MAX_PROPOSAL_FILES {
            return Err(invalid(format!(
                "a proposal changes 1 to {MAX_PROPOSAL_FILES} files"
            )));
        }
        let mut paths = BTreeSet::new();
        if !changes
            .iter()
            .all(|change| paths.insert(change.path.to_lowercase()))
        {
            return Err(invalid("a file is named twice"));
        }
        let size: usize = changes
            .iter()
            .map(|change| change.base_content.len() + change.content.len())
            .sum();
        if size > MAX_PROPOSAL_BYTES {
            return Err(invalid(format!(
                "the proposal holds more than {MAX_PROPOSAL_BYTES} bytes of text"
            )));
        }
        let (pending, decided): (Vec<Proposal>, Vec<Proposal>) = self
            .list()?
            .proposals
            .into_iter()
            .partition(Proposal::is_pending);
        let pending = pending.len();
        if pending >= MAX_PENDING_PROPOSALS {
            return Err(invalid(format!(
                "{MAX_PENDING_PROPOSALS} proposals already await review"
            )));
        }

        let proposal = Proposal {
            id: format!(
                "{created_unix_ms}-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ),
            kind,
            title,
            created_unix_ms,
            evidence,
            changes,
        };
        // Before saving, so that a failure here does not report a queued proposal as refused.
        // The list is newest first.
        for old in decided.iter().skip(MAX_DECIDED_PROPOSALS) {
            match fs::remove_file(self.file(&old.id)?) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
                _ => {}
            }
        }
        self.save(&proposal)?;
        Ok(proposal)
    }

    pub fn list(&self) -> Result<ProposalList, ProposalError> {
        let mut list = ProposalList::default();
        let entries = match fs::read_dir(&self.directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(list),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let name = entry?.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            match self.load(id) {
                Ok(proposal) => list.proposals.push(proposal),
                Err(error) => list.unreadable.push(format!("{name}: {error}")),
            }
        }
        list.proposals
            .sort_by(|a, b| (b.created_unix_ms, &b.id).cmp(&(a.created_unix_ms, &a.id)));
        list.unreadable.sort();
        Ok(list)
    }

    pub fn load(&self, id: &str) -> Result<Proposal, ProposalError> {
        let file = fs::File::open(self.file(id)?)?;
        let mut bytes = Vec::new();
        file.take(MAX_PROPOSAL_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_PROPOSAL_FILE_BYTES {
            return Err(invalid("the queue file is too large"));
        }
        serde_json::from_slice(&bytes)
            .ok()
            .and_then(|value| decode(&value))
            .filter(|proposal| proposal.id == id)
            .ok_or_else(|| invalid("the queue file is damaged"))
    }

    /// Writes one accepted change to the vault. `shown` is the proposal the person reviewed; it
    /// is refused if the queued one no longer matches it, or if the file changed since it was
    /// proposed.
    ///
    /// A file that already holds the proposed text is recorded as applied without writing, so
    /// an apply whose record could not be saved can be repeated and then undone.
    pub fn apply(
        &self,
        session: &VaultSession,
        shown: &Proposal,
        index: usize,
    ) -> Result<(), ProposalError> {
        let (mut proposal, change) = self.reviewed(shown, index)?;
        if change.state != ChangeState::Pending {
            return Err(invalid("this change was already decided"));
        }
        let reader = VaultReader::open(session.root_path())?;
        let target = sha256_hex(change.content.as_bytes());
        let revision = if check_unchanged(&reader, &change.path, Some(&target)).is_ok() {
            target
        } else {
            check_unchanged(&reader, &change.path, change.base_revision.as_deref())?;
            match change.base_revision {
                Some(base) => {
                    session
                        .write(VaultWriteRequest {
                            relative_path: PathBuf::from(&change.path),
                            expected_revision_sha256: Some(base),
                            bytes: change.content.into_bytes(),
                        })?
                        .read
                        .revision_sha256
                }
                None => {
                    session
                        .create_note(&change.path, change.content.as_bytes())?
                        .read
                        .revision_sha256
                }
            }
        };
        proposal.changes[index].state = ChangeState::Applied { revision };
        self.save(&proposal)
    }

    /// Declines one change. The vault is not written. Refused when the file already holds the
    /// proposed text, because a rejected change could not be undone.
    pub fn reject(
        &self,
        session: &VaultSession,
        shown: &Proposal,
        index: usize,
    ) -> Result<(), ProposalError> {
        let (mut proposal, change) = self.reviewed(shown, index)?;
        if change.state != ChangeState::Pending {
            return Err(invalid("this change was already decided"));
        }
        let reader = VaultReader::open(session.root_path())?;
        let target = sha256_hex(change.content.as_bytes());
        if check_unchanged(&reader, &change.path, Some(&target)).is_ok() {
            return Err(invalid(format!(
                "{} already holds this change; accept it to record it",
                change.path
            )));
        }
        proposal.changes[index].state = ChangeState::Rejected;
        self.save(&proposal)
    }

    /// Reverses an applied change: restores the earlier text, or moves a created note to the
    /// vault's `.trash`. Refused if the file changed since it was applied. A file that is
    /// already as it was before is only recorded as undone.
    pub fn undo(
        &self,
        session: &VaultSession,
        shown: &Proposal,
        index: usize,
    ) -> Result<(), ProposalError> {
        let (mut proposal, change) = self.reviewed(shown, index)?;
        let ChangeState::Applied { revision } = change.state else {
            return Err(invalid("only an applied change can be undone"));
        };
        let reader = VaultReader::open(session.root_path())?;
        let restored =
            check_unchanged(&reader, &change.path, change.base_revision.as_deref()).is_ok();
        if !restored {
            check_unchanged(&reader, &change.path, Some(&revision))?;
            if change.base_revision.is_some() {
                session.write(VaultWriteRequest {
                    relative_path: PathBuf::from(&change.path),
                    expected_revision_sha256: Some(revision),
                    bytes: change.base_content.into_bytes(),
                })?;
            } else {
                session.trash_note(&change.path, &revision)?;
            }
        }
        proposal.changes[index].state = ChangeState::Undone;
        self.save(&proposal)
    }

    /// The queued proposal, provided the change still is what the person was shown.
    fn reviewed(
        &self,
        shown: &Proposal,
        index: usize,
    ) -> Result<(Proposal, ProposedChange), ProposalError> {
        let proposal = self.load(&shown.id)?;
        match (proposal.changes.get(index), shown.changes.get(index)) {
            (Some(queued), Some(seen))
                if queued.path == seen.path
                    && queued.base_revision == seen.base_revision
                    && queued.base_content == seen.base_content
                    && queued.content == seen.content =>
            {
                let change = queued.clone();
                Ok((proposal, change))
            }
            _ => Err(invalid(
                "the queued proposal differs from the one shown; review it again",
            )),
        }
    }

    fn file(&self, id: &str) -> Result<PathBuf, ProposalError> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            return Err(invalid("not a proposal id"));
        }
        Ok(self.directory.join(format!("{id}.json")))
    }

    /// Replaces the queue file in one step, so a reader never sees part of it.
    fn save(&self, proposal: &Proposal) -> Result<(), ProposalError> {
        let target = self.file(&proposal.id)?;
        fs::create_dir_all(&self.directory)?;
        let temporary = target.with_extension(format!("{}.tmp", std::process::id()));
        let mut file = fs::File::create(&temporary)?;
        file.write_all(encode(proposal).to_string().as_bytes())?;
        file.sync_all()?;
        fs::rename(temporary, target)?;
        Ok(())
    }
}

/// A Markdown note path with forward slashes. Hidden folders are checked by the reader.
fn note_path(path: &str) -> Result<String, ProposalError> {
    let path = path.replace('\\', "/");
    let is_note = Path::new(&path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"));
    if !is_note {
        return Err(invalid(format!("only .md notes can be changed: {path}")));
    }
    Ok(path)
}

/// Checks one requested change against the file as it is now.
fn edit(reader: &VaultReader, request: EditRequest) -> Result<ProposedChange, ProposalError> {
    let path = note_path(&request.path)?;
    if request.content.len() > MAX_READER_FILE_BYTES {
        return Err(invalid(format!("the new text of {path} is too large")));
    }
    let (path, base_content) = match &request.revision {
        None => {
            if !reader.is_missing(&path) {
                // Refuses a hidden path before saying anything about it.
                reader.resolve(&path)?;
                return Err(invalid(format!(
                    "{path} exists; give the revision you read to change it"
                )));
            }
            (reader.new_file_path(&path)?, String::new())
        }
        Some(revision) => {
            let note = reader.read(&path)?;
            if note.revision_sha256 != *revision {
                return Err(ProposalError::Stale(note.path));
            }
            if note.content == request.content {
                return Err(invalid(format!("{} would not change", note.path)));
            }
            (note.path, note.content)
        }
    };
    Ok(ProposedChange {
        path,
        base_revision: request.revision,
        base_content,
        content: request.content,
        state: ChangeState::Pending,
    })
}

/// Fails unless the file is exactly at `revision`, or is absent when `revision` is `None`. The
/// path is checked again here because the queue is a file that others could edit.
fn check_unchanged(
    reader: &VaultReader,
    path: &str,
    revision: Option<&str>,
) -> Result<(), ProposalError> {
    note_path(path)?;
    let unchanged = match revision {
        Some(revision) => match reader.read(path) {
            Ok(note) => note.path == path && note.revision_sha256 == revision,
            Err(error @ VaultReaderError::Refused(_)) => return Err(error.into()),
            Err(_) => false,
        },
        None => reader.is_missing(path) && reader.new_file_path(path)? == path,
    };
    if unchanged {
        Ok(())
    } else {
        Err(ProposalError::Stale(path.to_owned()))
    }
}

/// The new note of a capture. Its frontmatter says when it was taken and that it is untrusted;
/// the text follows unchanged apart from surrounding blank lines.
fn capture(
    folder: &str,
    content: &str,
    source: Option<&str>,
    unix_ms: u64,
) -> Result<EditRequest, ProposalError> {
    let content = content.trim_matches(['\r', '\n']);
    if content.trim().is_empty() {
        return Err(invalid("there is nothing to capture"));
    }
    let source = match source.map(str::trim) {
        Some(source) if source.chars().count() > MAX_SOURCE_CHARS => {
            return Err(invalid(format!(
                "a source is at most {MAX_SOURCE_CHARS} characters"
            )));
        }
        // A JSON string is also a quoted YAML scalar, so the source cannot add properties.
        Some(source) if !source.is_empty() => format!("source: {}\n", Value::from(source)),
        _ => String::new(),
    };
    let (date, [hour, minute, second]) = utc(unix_ms / 1000);
    let folder = folder.trim_end_matches(['/', '\\']);
    let separator = if folder.is_empty() { "" } else { "/" };
    let millisecond = unix_ms % 1000;
    Ok(EditRequest {
        path: format!(
            "{folder}{separator}{date}-{hour:02}{minute:02}{second:02}-{millisecond:03}.md"
        ),
        revision: None,
        content: format!(
            "---\ncaptured: {date}T{hour:02}:{minute:02}:{second:02}Z\ntrust: untrusted\n\
             {source}---\n\n{content}\n"
        ),
    })
}

/// The UTC date as `YYYY-MM-DD`, and hour, minute and second, of a Unix time.
fn utc(unix_seconds: u64) -> (String, [u64; 3]) {
    // Days to civil date, after Howard Hinnant's `civil_from_days`.
    let days = unix_seconds / 86_400 + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    // Months counted from March, so that the leap day ends the year.
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    let second_of_day = unix_seconds % 86_400;
    (
        format!("{year:04}-{month:02}-{day:02}"),
        [
            second_of_day / 3600,
            second_of_day / 60 % 60,
            second_of_day % 60,
        ],
    )
}

fn checked_evidence(
    reader: &VaultReader,
    evidence: &[String],
) -> Result<Vec<String>, ProposalError> {
    if evidence.is_empty() || evidence.len() > MAX_PROPOSAL_FILES {
        return Err(invalid(format!(
            "1 to {MAX_PROPOSAL_FILES} evidence files are required"
        )));
    }
    evidence
        .iter()
        .map(|path| Ok(reader.resolve(path)?))
        .collect()
}

/// `content` with the open task on the one-based `line` checked off and nothing else changed.
fn complete_task(content: &str, line: usize) -> Result<String, ProposalError> {
    let not_a_task = || invalid(format!("line {line} is not an open task"));
    let mut lines: Vec<String> = content.split_inclusive('\n').map(str::to_owned).collect();
    let index = line.checked_sub(1).ok_or_else(not_a_task)?;
    let mut fence = None;
    for text in lines.iter().take(index) {
        let text = text.trim_end_matches(['\r', '\n']);
        if let Some((marker, length)) = fence {
            if is_closing_fence(text, marker, length) {
                fence = None;
            }
        } else {
            fence = opening_fence(text);
        }
    }
    let target = lines.get_mut(index).ok_or_else(not_a_task)?;
    let space = task_box(target)
        .filter(|(_, mark)| fence.is_none() && *mark == ' ')
        .map(|(space, _)| space)
        .ok_or_else(not_a_task)?;
    target.replace_range(space..=space, "x");
    Ok(lines.concat())
}

fn encode(proposal: &Proposal) -> Value {
    let changes: Vec<Value> = proposal
        .changes
        .iter()
        .map(|change| {
            let (state, applied_revision) = match &change.state {
                ChangeState::Pending => ("pending", None),
                ChangeState::Rejected => ("rejected", None),
                ChangeState::Applied { revision } => ("applied", Some(revision)),
                ChangeState::Undone => ("undone", None),
            };
            json!({
                "path": change.path,
                "base_revision": change.base_revision,
                "base_content": change.base_content,
                "content": change.content,
                "state": state,
                "applied_revision": applied_revision,
            })
        })
        .collect();
    json!({
        "id": proposal.id,
        "kind": proposal.kind.name(),
        "title": proposal.title,
        "created_unix_ms": proposal.created_unix_ms,
        "evidence": proposal.evidence,
        "changes": changes,
    })
}

fn decode(value: &Value) -> Option<Proposal> {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let kind = [
        ProposalKind::Edit,
        ProposalKind::Task,
        ProposalKind::Receipt,
        ProposalKind::Capture,
    ]
    .into_iter()
    .find(|kind| value["kind"] == kind.name())?;
    let changes = value["changes"]
        .as_array()?
        .iter()
        .map(|change| {
            let state = match change["state"].as_str()? {
                "pending" => ChangeState::Pending,
                "rejected" => ChangeState::Rejected,
                "applied" => ChangeState::Applied {
                    revision: text(&change["applied_revision"])?,
                },
                "undone" => ChangeState::Undone,
                _ => return None,
            };
            let base_revision = match &change["base_revision"] {
                Value::Null => None,
                revision => Some(text(revision)?),
            };
            let base_content = text(&change["base_content"])?;
            // The diff and undo rely on the kept text being the text that was proposed against.
            let consistent = match &base_revision {
                Some(revision) => sha256_hex(base_content.as_bytes()) == *revision,
                None => base_content.is_empty(),
            };
            if !consistent {
                return None;
            }
            Some(ProposedChange {
                path: text(&change["path"])?,
                base_revision,
                base_content,
                content: text(&change["content"])?,
                state,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Proposal {
        id: text(&value["id"])?,
        kind,
        title: text(&value["title"])?,
        created_unix_ms: value["created_unix_ms"].as_u64()?,
        evidence: value["evidence"]
            .as_array()?
            .iter()
            .map(text)
            .collect::<Option<Vec<_>>>()?,
        changes,
    })
}

#[cfg(test)]
mod tests;
