//! Application services that compose document and vault behavior without UI dependencies.

mod ai;
mod bases;
mod bookmarks;
mod context;
mod health;
mod index;
mod properties;
mod reader;
mod retrieval;

pub use ai::*;
pub use bases::{
    BaseCollectionIssue, BaseFileEvaluation, BaseFileEvaluationError, BaseFileListing,
    BaseFileListingError, BaseFilePath, EmbeddedBaseEvaluation, EmbeddedBaseEvaluationError,
    EmbeddedBaseListing, EmbeddedBaseListingError, MAX_BASE_FILE_COUNT, MAX_BASE_FILE_SOURCE_BYTES,
    MAX_BASE_NOTE_COUNT, MAX_BASE_NOTE_SOURCE_BYTES, MAX_BASE_TOTAL_SOURCE_BYTES,
};
pub use bookmarks::*;
pub use context::*;
pub use health::*;
pub use index::*;
pub use properties::*;
pub use reader::*;
pub use retrieval::*;

use openobsidian_doc::encode_canvas;
pub use openobsidian_doc::{
    CanvasDocument, CanvasEdgeProjection, CanvasField, CanvasNodeContent, CanvasNodeProjection,
    parse_canvas,
};
pub use openobsidian_vault::{
    LinkKind, LinkReference, LinkRenameAction, LinkResolution, LinkResolutionStatus,
    LinkSubpathSlice, LinkSubpathStatus, MAX_NOTE_SOURCE_PREVIEW_BYTES, MarkdownPreviewAnalysis,
    MarkdownPreviewDisposition, MarkdownUnsupportedSyntax, TransclusionBlockReason,
    TransclusionGuard, VaultBoundedRead, VaultConfiguration, VaultConflictAction,
    VaultConflictRead, VaultConflictResolution, VaultCreateResult, VaultError, VaultExportEntry,
    VaultExportFailure, VaultExportLimits, VaultExportPreview, VaultExportResult, VaultExportSkip,
    VaultExportSkipReason, VaultFileInventory, VaultFileStat, VaultHistoryCleanup,
    VaultHistoryKind, VaultHistoryPlan, VaultHistoryPolicy, VaultHistoryRecord, VaultInlineImage,
    VaultLinkResolution, VaultNoteEmbedDisposition, VaultNoteEmbedNode, VaultNoteEmbedReport,
    VaultNoteEmbedResolution, VaultReadPreview, VaultRenamePreview, VaultRenameRecoveryIssue,
    VaultRenameRecoveryReport, VaultRenameResult, VaultWatchError, VaultWatchEventBatch,
    VaultWatchEventKind, VaultWatchHint, VaultWatchPoll, VaultWatcher, VaultWriteRecoveryIssue,
    VaultWriteRecoveryReport, VaultWriteRequest, VaultWriteResult, analyze_markdown_preview,
    plan_history_retention,
};
use openobsidian_vault::{
    VaultCreateRequest, VaultEntry, VaultRead, VaultSnapshotEntryKind, VaultStore,
};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Maximum Canvas source bytes parsed for text-card preview and editing.
/// Markdown note previews retain their separate 16 KiB limit.
pub const MAX_CANVAS_SOURCE_BYTES: usize = 4 * 1024 * 1024;

/// Application session for a vault and its app-owned history directory.
#[derive(Clone, Debug)]
pub struct VaultSession {
    store: VaultStore,
    entries: Vec<VaultEntry>,
    write_recovery: VaultWriteRecoveryReport,
    rename_recovery: VaultRenameRecoveryReport,
    app_data_root: PathBuf,
}

impl VaultSession {
    /// Opens a vault with a separately managed app-data directory.
    pub fn open(
        root: impl AsRef<Path>,
        app_data_root: impl AsRef<Path>,
    ) -> Result<Self, VaultError> {
        let app_data_root = app_data_root.as_ref().to_path_buf();
        let store = VaultStore::open(root, &app_data_root)?;
        let write_recovery = store.recover_pending_writes()?;
        let rename_recovery = store.recover_pending_rename_transactions()?;
        let entries = store.root().scan_markdown()?;
        Ok(Self {
            store,
            entries,
            write_recovery,
            rename_recovery,
            app_data_root,
        })
    }

    /// Returns the current Markdown listing captured when the session opened or refreshed.
    pub fn entries(&self) -> &[VaultEntry] {
        &self.entries
    }

    /// Lists bounded, regular `.base` files from a fresh stable vault snapshot.
    ///
    /// Snapshotting hashes every regular vault file, so call this off the UI frame.
    pub fn list_base_files(&self) -> Result<BaseFileListing, BaseFileListingError> {
        bases::list_base_files(self.store.root())
    }

    /// Parses embedded Bases definitions from one complete, stable Markdown note.
    ///
    /// Snapshotting hashes every regular vault file, so call this off the UI frame.
    pub fn list_embedded_bases(
        &self,
        relative_path: impl AsRef<Path>,
    ) -> Result<EmbeddedBaseListing, EmbeddedBaseListingError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        bases::list_embedded_bases(self.store.root(), &relative_path)
    }

    /// Evaluates one `.base` file against a fresh, bounded Markdown collection.
    ///
    /// Snapshotting hashes every regular vault file, so call this off the UI frame.
    pub fn evaluate_base_file(
        &self,
        relative_path: impl AsRef<Path>,
        view_name: &str,
    ) -> Result<BaseFileEvaluation, BaseFileEvaluationError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        bases::evaluate_base_file(self.store.root(), &relative_path, view_name)
    }

    /// Evaluates a `.base` view by its source index, preserving duplicate and unnamed views.
    ///
    /// Snapshotting hashes every regular vault file, so call this off the UI frame.
    pub fn evaluate_base_file_by_view_index(
        &self,
        relative_path: impl AsRef<Path>,
        view_index: usize,
    ) -> Result<BaseFileEvaluation, BaseFileEvaluationError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        bases::evaluate_base_file_by_view_index(self.store.root(), &relative_path, view_index)
    }

    /// Evaluates one source-indexed view from a current embedded Bases listing.
    ///
    /// The note revision and full vault snapshot are checked again before and after collection.
    /// Snapshotting hashes every regular vault file, so call this off the UI frame.
    pub fn evaluate_embedded_base_by_view_index(
        &self,
        listing: &EmbeddedBaseListing,
        definition_index: usize,
        view_index: usize,
    ) -> Result<EmbeddedBaseEvaluation, EmbeddedBaseEvaluationError> {
        bases::evaluate_embedded_base_by_view_index(
            self.store.root(),
            listing,
            definition_index,
            view_index,
        )
    }

    /// Builds an in-memory link, tag, heading, graph, and search index of the whole vault.
    ///
    /// Snapshotting hashes every regular vault file and every note is read, so call this off
    /// the UI frame.
    pub fn build_index(&self) -> Result<VaultIndex, VaultError> {
        let snapshot = self.store.root().snapshot()?;
        let all_paths = snapshot
            .entries
            .iter()
            .filter(|entry| entry.kind == VaultSnapshotEntryKind::File)
            .map(|entry| index::slash_path(&entry.relative_path))
            .collect();
        // Scan fresh: the cached listing is stale after notes are created or trashed.
        let entries = self.store.root().scan_markdown()?;
        let mut notes = Vec::with_capacity(entries.len());
        for entry in &entries {
            let read = self.read(&entry.relative_path)?;
            notes.push((
                index::slash_path(&entry.relative_path),
                read.document.as_bytes().to_vec(),
            ));
        }
        Ok(VaultIndex::build(all_paths, notes))
    }

    /// Returns the recovery outcome processed before the Markdown listing was scanned.
    pub fn rename_recovery_report(&self) -> &VaultRenameRecoveryReport {
        &self.rename_recovery
    }

    /// Returns the interrupted single-file write recovery outcome from open.
    pub fn write_recovery_report(&self) -> &VaultWriteRecoveryReport {
        &self.write_recovery
    }

    /// Lists bounded, no-follow regular-file metadata for the whole vault without
    /// reading or hashing bodies. `complete` is false when any cap was reached.
    pub fn inventory_regular_files(&self) -> Result<VaultFileInventory, VaultError> {
        self.store.root().inventory_regular_files()
    }

    /// Reads a regular file without following symlinks and refuses to return more
    /// than `max_bytes`.
    pub fn read_regular_file_bounded(
        &self,
        relative_path: impl AsRef<Path>,
        max_bytes: u64,
    ) -> Result<VaultBoundedRead, VaultError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        self.store
            .root()
            .read_regular_file_bounded(relative_path, max_bytes)
    }

    /// Plans an export of notes and Canvas files to `destination` without
    /// writing anything: files to write, collisions, skipped entries and caps.
    pub fn preview_export(
        &self,
        destination: impl AsRef<Path>,
        limits: &VaultExportLimits,
    ) -> Result<VaultExportPreview, VaultError> {
        self.store.root().preview_export(destination, limits)
    }

    /// Exports notes and Canvas files byte for byte to `destination` without the
    /// app database. Never overwrites, never follows symlinks, honors the caps.
    pub fn export_notes_and_canvas(
        &self,
        destination: impl AsRef<Path>,
        limits: &VaultExportLimits,
    ) -> Result<VaultExportResult, VaultError> {
        self.store
            .root()
            .export_notes_and_canvas(destination, limits)
    }

    /// Returns sorted root `.obsidian` and `.obsidian-*` directory names without writing.
    pub fn discover_configuration_folders(&self) -> Result<Vec<String>, VaultError> {
        self.store.root().discover_configuration_folders()
    }

    /// Read-only discovery of configuration JSON and style assets. Never writes.
    pub fn discover_configuration(&self) -> Result<VaultConfiguration, VaultError> {
        self.store.root().discover_configuration()
    }

    /// Returns the canonical vault root path.
    pub fn root_path(&self) -> &Path {
        self.store.root().path()
    }

    /// Returns a content-addressed revision of every regular file and symlink in the vault.
    /// Snapshotting walks and hashes the full tree, so call this off the UI frame.
    pub fn snapshot_revision_sha256(&self) -> Result<String, VaultError> {
        self.store
            .root()
            .snapshot()
            .map(|snapshot| snapshot.revision_sha256)
    }

    /// Resolves an existing regular file beneath the vault without following symlinks.
    pub fn resolve_regular_file_path(
        &self,
        relative_path: impl AsRef<Path>,
    ) -> Result<std::path::PathBuf, VaultError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        self.store.root().resolve_regular_file_path(relative_path)
    }

    /// Reads a vault file through the root-confinement and revision-hashing boundary.
    /// Portable path separators are normalized to match journaled writes.
    pub fn read(&self, relative_path: impl AsRef<Path>) -> Result<VaultRead, VaultError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        self.store.root().read(relative_path)
    }

    /// Reads a bounded, lossless source prefix and its full revision when the note fits the limit.
    pub fn read_preview(
        &self,
        relative_path: impl AsRef<Path>,
    ) -> Result<VaultReadPreview, VaultError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        self.store.root().read_preview(relative_path)
    }

    /// The changes proposed for this vault, kept in its app-data directory.
    pub fn proposal_queue(&self) -> ProposalQueue {
        ProposalQueue::new(&self.app_data_root)
    }

    /// Writes source bytes through the vault journal after checking the expected SHA-256 revision.
    pub fn write(&self, request: VaultWriteRequest) -> Result<VaultWriteResult, VaultError> {
        self.store.write(request)
    }

    /// Persists a text-card edit only when the Canvas still matches the caller's observed
    /// revision. The vault write repeats that revision check to catch changes between read
    /// and write. This operation never creates a Markdown note.
    pub fn edit_canvas_text_node(
        &self,
        relative_path: impl AsRef<Path>,
        expected_revision_sha256: &str,
        node_id: &str,
        text: &str,
    ) -> Result<VaultWriteResult, CanvasEditError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        if !relative_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("canvas"))
        {
            return Err(CanvasEditError::NotCanvasFile(relative_path));
        }

        let snapshot = self
            .store
            .root()
            .read_preview_with_limit(&relative_path, MAX_CANVAS_SOURCE_BYTES)?;
        if snapshot.truncated {
            return Err(CanvasEditError::TooLarge { relative_path });
        }
        let current_revision =
            snapshot
                .revision_sha256
                .ok_or_else(|| CanvasEditError::TooLarge {
                    relative_path: relative_path.clone(),
                })?;
        if current_revision != expected_revision_sha256 {
            return Err(CanvasEditError::StaleRevision {
                relative_path: relative_path.clone(),
                expected_revision: expected_revision_sha256.to_owned(),
                current_revision,
            });
        }

        if text.len() > MAX_CANVAS_SOURCE_BYTES {
            return Err(CanvasEditError::TooLarge { relative_path });
        }
        let mut document = parse_canvas(snapshot.source.as_bytes())?;
        document.edit_text_node(node_id, text)?;
        let bytes = encode_canvas(&document)?;
        if bytes.len() > MAX_CANVAS_SOURCE_BYTES {
            return Err(CanvasEditError::TooLarge { relative_path });
        }
        Ok(self.write(VaultWriteRequest {
            relative_path: relative_path.to_path_buf(),
            expected_revision_sha256: Some(current_revision),
            bytes,
        })?)
    }

    /// Reads one bounded Canvas snapshot and extracts the exact text from one text card.
    /// The returned revision identifies the bytes used for the preview and can be passed to
    /// `create_canvas_note_from_text_node` to reject a stale preview.
    pub fn preview_canvas_text_node(
        &self,
        relative_path: impl AsRef<Path>,
        node_id: &str,
    ) -> Result<CanvasTextNodePreview, CanvasTextNodePreviewError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        if !relative_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("canvas"))
        {
            return Err(CanvasTextNodePreviewError::NotCanvasFile(relative_path));
        }

        let snapshot = self
            .store
            .root()
            .read_preview_with_limit(&relative_path, MAX_CANVAS_SOURCE_BYTES)?;
        if snapshot.truncated {
            return Err(CanvasTextNodePreviewError::TooLarge { relative_path });
        }
        let revision_sha256 =
            snapshot
                .revision_sha256
                .ok_or_else(|| CanvasTextNodePreviewError::TooLarge {
                    relative_path: relative_path.clone(),
                })?;
        let document = parse_canvas(snapshot.source.as_bytes())?;
        let text = document.extract_text_node(node_id)?.to_owned();

        Ok(CanvasTextNodePreview {
            relative_path,
            revision_sha256,
            node_id: node_id.to_owned(),
            text,
        })
    }

    /// Reads one bounded Canvas snapshot and validates it against the caller's
    /// observed revision, then creates a note from that snapshot's exact text-card
    /// contents. An external Canvas edit after the read is not atomically excluded.
    /// This API never modifies the Canvas.
    pub fn create_canvas_note_from_text_node(
        &self,
        canvas_relative_path: impl AsRef<Path>,
        expected_canvas_revision_sha256: &str,
        node_id: &str,
        note_relative_path: impl AsRef<Path>,
    ) -> Result<CanvasNoteCreateResult, CanvasNoteCreateError> {
        let canvas_relative_path = normalize_portable_path(canvas_relative_path.as_ref())?;
        let note_relative_path = normalize_portable_path(note_relative_path.as_ref())?;
        if !canvas_relative_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("canvas"))
        {
            return Err(CanvasNoteCreateError::NotCanvasFile(canvas_relative_path));
        }
        if !note_relative_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        {
            return Err(VaultError::NotMarkdownNote(note_relative_path).into());
        }

        let snapshot = self
            .store
            .root()
            .read_preview_with_limit(&canvas_relative_path, MAX_CANVAS_SOURCE_BYTES)?;
        if snapshot.truncated {
            return Err(CanvasNoteCreateError::TooLarge {
                relative_path: canvas_relative_path,
            });
        }
        let current_revision =
            snapshot
                .revision_sha256
                .ok_or_else(|| CanvasNoteCreateError::TooLarge {
                    relative_path: canvas_relative_path.clone(),
                })?;
        if current_revision != expected_canvas_revision_sha256 {
            return Err(CanvasNoteCreateError::StaleRevision {
                relative_path: canvas_relative_path,
                expected_revision: expected_canvas_revision_sha256.to_owned(),
                current_revision,
            });
        }

        let document = parse_canvas(snapshot.source.as_bytes())?;
        let text = document.extract_text_node(node_id)?;
        let created = self.store.create_new(VaultCreateRequest {
            relative_path: note_relative_path.clone(),
            bytes: text.as_bytes().to_vec(),
        })?;

        Ok(CanvasNoteCreateResult {
            relative_path: note_relative_path,
            created,
        })
    }

    /// Extracts a note's links and resolves them against a stable, confined vault snapshot.
    pub fn resolve_links_for_note(
        &self,
        relative_path: impl AsRef<Path>,
    ) -> Result<Vec<VaultLinkResolution>, VaultError> {
        self.store.root().resolve_links_for_note(relative_path)
    }

    /// Resolves a bounded note embed through the vault's snapshot and path guards.
    pub fn resolve_note_embed(
        &self,
        current_path: impl AsRef<Path>,
        reference: &LinkReference,
        depth: usize,
        chain: &[String],
    ) -> Result<VaultNoteEmbedResolution, VaultError> {
        self.store
            .root()
            .resolve_note_embed(current_path, reference, depth, chain)
    }

    /// Resolves bounded note embeds and their nested Markdown embeds from one stable snapshot.
    pub fn resolve_note_embeds_for_note(
        &self,
        relative_path: impl AsRef<Path>,
    ) -> Result<VaultNoteEmbedReport, VaultError> {
        self.store
            .root()
            .resolve_note_embeds_for_note(relative_path)
    }

    /// Builds a read-only rename preview bound to the current vault snapshot.
    pub fn build_rename_preview(
        &self,
        old_path: impl AsRef<Path>,
        new_path: impl AsRef<Path>,
    ) -> Result<VaultRenamePreview, VaultError> {
        self.store.root().build_rename_preview(old_path, new_path)
    }

    /// Applies a previously reviewed, vault-bound rename preview.
    pub fn apply_rename_preview(
        &self,
        preview: &VaultRenamePreview,
    ) -> Result<VaultRenameResult, VaultError> {
        self.store.apply_rename_preview(preview)
    }

    /// Creates a new Markdown note (never overwriting) and any missing parent folders.
    ///
    /// The cached listing is not changed; call `refresh_entries` afterwards.
    pub fn create_note(
        &self,
        relative_path: impl AsRef<Path>,
        contents: &[u8],
    ) -> Result<VaultCreateResult, VaultError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        if !relative_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        {
            return Err(VaultError::NotMarkdownNote(relative_path));
        }
        if let Some(parent) = relative_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            self.store.create_folder(parent)?;
        }
        self.store.create_new(VaultCreateRequest {
            relative_path,
            bytes: contents.to_vec(),
        })
    }

    /// Creates a vault folder and missing parents, returning the normalized path.
    ///
    /// The cached listing is not changed; call `refresh_entries` afterwards.
    pub fn create_folder(&self, relative_path: impl AsRef<Path>) -> Result<PathBuf, VaultError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        self.store.create_folder(relative_path)
    }

    /// Moves a note into the vault's `.trash/` folder after checking its revision.
    ///
    /// Only regular `.md` files are accepted. The cached listing is not changed;
    /// call `refresh_entries` afterwards.
    pub fn trash_note(
        &self,
        relative_path: impl AsRef<Path>,
        expected_revision_sha256: &str,
    ) -> Result<openobsidian_vault::VaultTrashResult, VaultError> {
        let relative_path = normalize_portable_path(relative_path.as_ref())?;
        if !relative_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        {
            return Err(VaultError::NotMarkdownNote(relative_path));
        }
        self.store
            .trash_file(relative_path, expected_revision_sha256)
    }

    /// Refreshes the session's Markdown listing after a committed vault operation.
    pub fn refresh_entries(&mut self) -> Result<(), VaultError> {
        self.entries = self.store.root().scan_markdown()?;
        Ok(())
    }

    /// Lists validated recovery, failed-write and conflict records.
    pub fn history_records(&self) -> Result<Vec<VaultHistoryRecord>, VaultError> {
        self.store.history_records()
    }

    /// Builds a fresh, read-only age and size retention plan.
    pub fn history_retention_plan(
        &self,
        policy: VaultHistoryPolicy,
    ) -> Result<VaultHistoryPlan, VaultError> {
        self.store.history_retention_plan(policy, SystemTime::now())
    }

    /// Cleans only records made pruneable by the selected policy.
    pub fn cleanup_history(
        &self,
        policy: VaultHistoryPolicy,
    ) -> Result<VaultHistoryCleanup, VaultError> {
        self.store.cleanup_history(policy)
    }

    /// Reads incoming conflict bytes after validating the record and relative path.
    pub fn read_conflict(
        &self,
        id: &str,
        relative_path: impl AsRef<Path>,
    ) -> Result<VaultConflictRead, VaultError> {
        self.store.read_conflict(id, relative_path)
    }

    /// Resolves one conflict after the caller explicitly chooses which version to keep.
    pub fn resolve_conflict(
        &self,
        id: &str,
        relative_path: impl AsRef<Path>,
        action: VaultConflictAction,
    ) -> Result<VaultConflictResolution, VaultError> {
        self.store.resolve_conflict(id, relative_path, action)
    }
}

/// A newly created note copied from one revision-checked Canvas text card.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CanvasNoteCreateResult {
    /// The normalized vault-relative path of the new note.
    pub relative_path: PathBuf,
    /// The created bytes, revision, and journal operation identifier.
    pub created: VaultCreateResult,
}

/// Failure to read a bounded, revisioned Canvas text-card preview.
#[derive(Debug, thiserror::Error)]
pub enum CanvasTextNodePreviewError {
    /// The source path does not have a `.canvas` extension.
    #[error("vault path is not a Canvas file: {0}")]
    NotCanvasFile(PathBuf),
    /// The Canvas exceeds the bounded source-preview size.
    #[error("Canvas is too large to preview safely: {relative_path}")]
    TooLarge { relative_path: PathBuf },
    /// The Canvas could not be parsed or the requested text card could not be extracted.
    #[error(transparent)]
    Canvas(#[from] openobsidian_doc::CanvasError),
    /// The confined vault read failed.
    #[error(transparent)]
    Vault(#[from] VaultError),
}

/// Exact text and source revision captured for an explicit Canvas text-card preview.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CanvasTextNodePreview {
    /// The normalized vault-relative Canvas path.
    pub relative_path: PathBuf,
    /// SHA-256 of the complete Canvas bytes used for this preview.
    pub revision_sha256: String,
    /// The uniquely selected text-card ID.
    pub node_id: String,
    /// Exact text-card contents, including whitespace and line endings.
    pub text: String,
}

fn normalize_portable_path(relative_path: &Path) -> Result<PathBuf, VaultError> {
    let relative_path = relative_path.to_str().ok_or(VaultError::InvalidPath)?;
    Ok(PathBuf::from(relative_path.replace('\\', "/")))
}

/// Failure to apply a revision-checked Canvas text-card edit.
#[derive(Debug, thiserror::Error)]
pub enum CanvasEditError {
    /// The source path does not have a `.canvas` extension.
    #[error("vault path is not a Canvas file: {0}")]
    NotCanvasFile(PathBuf),
    /// The Canvas exceeds the bounded source size accepted for text-card edits.
    #[error("Canvas is too large to edit safely: {relative_path}")]
    TooLarge { relative_path: PathBuf },
    /// The caller's Canvas snapshot became stale before the edit started.
    #[error("Canvas revision changed for {relative_path}; reopen it before editing")]
    StaleRevision {
        relative_path: PathBuf,
        expected_revision: String,
        current_revision: String,
    },
    /// The Canvas could not be parsed, edited, or encoded.
    #[error(transparent)]
    Canvas(#[from] openobsidian_doc::CanvasError),
    /// The confined vault read or revision-checked journal write failed.
    #[error(transparent)]
    Vault(#[from] VaultError),
}

/// Failure to create a note from a revision-checked Canvas text card.
#[derive(Debug, thiserror::Error)]
pub enum CanvasNoteCreateError {
    /// The source path does not have a `.canvas` extension.
    #[error("vault path is not a Canvas file: {0}")]
    NotCanvasFile(PathBuf),
    /// The Canvas exceeds the bounded source size accepted for text-card creation.
    #[error("Canvas is too large to create a note safely: {relative_path}")]
    TooLarge { relative_path: PathBuf },
    /// The caller's Canvas snapshot became stale before extraction started.
    #[error("Canvas revision changed for {relative_path}; reopen it before creating a note")]
    StaleRevision {
        relative_path: PathBuf,
        expected_revision: String,
        current_revision: String,
    },
    /// The Canvas could not be parsed or the text card could not be extracted.
    #[error(transparent)]
    Canvas(#[from] openobsidian_doc::CanvasError),
    /// The confined read or create-only vault operation failed.
    #[error(transparent)]
    Vault(#[from] VaultError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use openobsidian_doc::CanvasError;
    use openobsidian_vault::VaultRoot;
    use serde_json::Value;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const C06_TEXT_CARD_VAULT_FIXTURE: &str =
        include_str!("../../../fixtures/c06-text-card-vault.json");

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    struct TempTree(PathBuf);

    impl TempTree {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "openobsidian-engine-{}-{}",
                std::process::id(),
                NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn layout(&self) -> (PathBuf, PathBuf) {
            let vault = self.0.join("vault");
            let app_data = self.0.join("app-data");
            fs::create_dir_all(&vault).unwrap();
            fs::create_dir_all(&app_data).unwrap();
            (vault, app_data)
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fixture_edit_persists_only_the_selected_canvas_text_without_creating_a_note() {
        let fixture: Value = serde_json::from_str(C06_TEXT_CARD_VAULT_FIXTURE)
            .expect("C06.1 vault edit fixture must be valid JSON");
        assert_eq!(fixture["schema_version"], 1);
        assert_eq!(fixture["id"], "fixture:c06-text-card-vault");
        assert!(
            fixture["invariants"]["text_card_edit_never_creates_a_markdown_note"]
                .as_bool()
                .expect("fixture note-creation invariant must be a boolean")
        );

        for case in fixture["valid_edits"]
            .as_array()
            .expect("C06.1 fixture must contain valid edits")
        {
            let case_id = case["id"]
                .as_str()
                .expect("valid edit case must have an id");
            let canvas_path = case["canvas_path"]
                .as_str()
                .expect("valid edit case must have a Canvas path");
            let storage_path = case["storage_path"].as_str().unwrap_or(canvas_path);
            let note_path = case["note_path"]
                .as_str()
                .expect("valid edit case must identify the note that must not be created");
            let node_id = case["node_id"]
                .as_str()
                .expect("valid edit case must have a node ID");
            let new_text = case["new_text"]
                .as_str()
                .expect("valid edit case must have replacement text");
            let source = serde_json::to_vec(&case["before"]).unwrap_or_else(|error| {
                panic!("{case_id}: Canvas before value must encode: {error}")
            });

            let temporary = TempTree::new();
            let (vault, app_data) = temporary.layout();
            fs::create_dir_all(vault.join("Notes"))
                .unwrap_or_else(|error| panic!("{case_id}: create Notes folder: {error}"));
            if let Some(parent) = PathBuf::from(storage_path).parent() {
                fs::create_dir_all(vault.join(parent))
                    .unwrap_or_else(|error| panic!("{case_id}: create Canvas folder: {error}"));
            }
            for untouched in case["untouched_files"]
                .as_array()
                .expect("valid edit case must list files that must remain unchanged")
            {
                let path = untouched["path"]
                    .as_str()
                    .expect("untouched file must have a relative path");
                let text = untouched["text"]
                    .as_str()
                    .expect("untouched file fixture must contain UTF-8 text");
                fs::write(vault.join(path), text.as_bytes())
                    .unwrap_or_else(|error| panic!("{case_id}: seed {path}: {error}"));
            }
            fs::write(vault.join(storage_path), &source)
                .unwrap_or_else(|error| panic!("{case_id}: seed Canvas: {error}"));

            let session = VaultSession::open(&vault, &app_data)
                .unwrap_or_else(|error| panic!("{case_id}: open fixture vault: {error}"));
            let observed = session
                .read(canvas_path)
                .unwrap_or_else(|error| panic!("{case_id}: read Canvas: {error}"));
            let result = session
                .edit_canvas_text_node(canvas_path, &observed.revision_sha256, node_id, new_text)
                .unwrap_or_else(|error| panic!("{case_id}: persist Canvas edit: {error}"));
            let persisted = session
                .read(canvas_path)
                .unwrap_or_else(|error| panic!("{case_id}: read persisted Canvas: {error}"));
            let actual: Value = serde_json::from_slice(persisted.document.as_bytes())
                .unwrap_or_else(|error| {
                    panic!("{case_id}: persisted Canvas must be JSON: {error}")
                });

            assert_eq!(
                actual, case["after"],
                "{case_id}: only expected Canvas JSON is persisted"
            );
            assert_eq!(
                result.read, persisted,
                "{case_id}: write result matches vault readback"
            );
            assert_ne!(
                persisted.revision_sha256, observed.revision_sha256,
                "{case_id}: persisted text edit has a new revision"
            );
            assert!(
                !vault.join(note_path).exists(),
                "{case_id}: editing a card must not create a Markdown note"
            );
            for untouched in case["untouched_files"].as_array().unwrap() {
                let path = untouched["path"].as_str().unwrap();
                let text = untouched["text"].as_str().unwrap();
                assert_eq!(
                    fs::read(vault.join(path)).unwrap(),
                    text.as_bytes(),
                    "{case_id}: edit must leave {path} unchanged"
                );
            }
        }
    }

    #[test]
    fn fixture_invalid_canvas_edits_and_stale_revisions_do_not_write_or_create_notes() {
        let fixture: Value = serde_json::from_str(C06_TEXT_CARD_VAULT_FIXTURE)
            .expect("C06.1 vault edit fixture must be valid JSON");

        for case in fixture["invalid_edits"]
            .as_array()
            .expect("C06.1 fixture must contain invalid edits")
        {
            let case_id = case["id"]
                .as_str()
                .expect("invalid edit case must have an id");
            let canvas_path = case["canvas_path"].as_str().unwrap();
            let node_id = case["node_id"].as_str().unwrap();
            let expected_error = case["error"].as_str().unwrap();
            let source = serde_json::to_vec(&case["before"]).unwrap_or_else(|error| {
                panic!("{case_id}: Canvas before value must encode: {error}")
            });
            let temporary = TempTree::new();
            let (vault, app_data) = temporary.layout();
            fs::write(vault.join(canvas_path), &source)
                .unwrap_or_else(|error| panic!("{case_id}: seed Canvas: {error}"));
            let session = VaultSession::open(&vault, &app_data)
                .unwrap_or_else(|error| panic!("{case_id}: open fixture vault: {error}"));
            let observed = session.read(canvas_path).unwrap();
            let error = session
                .edit_canvas_text_node(canvas_path, &observed.revision_sha256, node_id, "changed")
                .expect_err("invalid fixture edit must fail");

            let expected_error_matches = match expected_error {
                "node_not_found" => matches!(
                    &error,
                    CanvasEditError::Canvas(CanvasError::NodeNotFound(_))
                ),
                "ambiguous_node_id" => matches!(
                    &error,
                    CanvasEditError::Canvas(CanvasError::AmbiguousNodeId(_))
                ),
                "not_text_node" => {
                    matches!(&error, CanvasEditError::Canvas(CanvasError::NotTextNode(_)))
                }
                other => panic!("{case_id}: unsupported error fixture {other}"),
            };
            assert!(expected_error_matches, "{case_id}: received {error:?}");
            assert_eq!(
                fs::read(vault.join(canvas_path)).unwrap(),
                source,
                "{case_id}: rejected edit must preserve Canvas bytes"
            );
            assert!(
                !vault.join("Notes/Created.md").exists(),
                "{case_id}: rejected edit must not create a Markdown note"
            );
        }

        for case in fixture["stale_edits"]
            .as_array()
            .expect("C06.1 fixture must contain stale-revision cases")
        {
            let case_id = case["id"].as_str().expect("stale case must have an id");
            let canvas_path = case["canvas_path"].as_str().unwrap();
            let node_id = case["node_id"].as_str().unwrap();
            let note_path = case["note_path"].as_str().unwrap();
            let source = serde_json::to_vec(&case["before"]).unwrap();
            let external_bytes = serde_json::to_vec(&case["external_after"]).unwrap();
            let temporary = TempTree::new();
            let (vault, app_data) = temporary.layout();
            fs::write(vault.join(canvas_path), &source)
                .unwrap_or_else(|error| panic!("{case_id}: seed Canvas: {error}"));
            let session = VaultSession::open(&vault, &app_data)
                .unwrap_or_else(|error| panic!("{case_id}: open fixture vault: {error}"));
            let observed = session.read(canvas_path).unwrap();
            fs::write(vault.join(canvas_path), &external_bytes).unwrap_or_else(|error| {
                panic!("{case_id}: simulate an external Canvas edit: {error}")
            });
            let external_revision = session.read(canvas_path).unwrap().revision_sha256;
            let error = session
                .edit_canvas_text_node(
                    canvas_path,
                    &observed.revision_sha256,
                    node_id,
                    case["new_text"].as_str().unwrap(),
                )
                .expect_err("stale Canvas edit must be rejected");

            match error {
                CanvasEditError::StaleRevision {
                    relative_path,
                    expected_revision,
                    current_revision,
                } => {
                    assert_eq!(
                        relative_path,
                        PathBuf::from(canvas_path),
                        "{case_id}: stale path"
                    );
                    assert_eq!(
                        expected_revision, observed.revision_sha256,
                        "{case_id}: observed revision"
                    );
                    assert_eq!(
                        current_revision, external_revision,
                        "{case_id}: current revision"
                    );
                }
                other => panic!("{case_id}: expected stale revision error, received {other:?}"),
            }
            assert_eq!(
                fs::read(vault.join(canvas_path)).unwrap(),
                external_bytes,
                "{case_id}: stale edit must preserve the external Canvas bytes"
            );
            assert!(
                !vault.join(note_path).exists(),
                "{case_id}: stale edit must not create a Markdown note"
            );
        }
    }

    #[test]
    fn fixture_creates_notes_from_canvas_text_without_changing_canvas_or_siblings() {
        let fixture: Value = serde_json::from_str(C06_TEXT_CARD_VAULT_FIXTURE)
            .expect("C06.1 vault fixture must be valid JSON");
        for case in fixture["valid_creations"]
            .as_array()
            .expect("C06.1 fixture must contain valid note creations")
        {
            let case_id = case["id"].as_str().unwrap();
            let canvas_path = case["canvas_path"].as_str().unwrap();
            let canvas_storage_path = case["canvas_storage_path"].as_str().unwrap_or(canvas_path);
            let note_path = case["note_path"].as_str().unwrap();
            let note_storage_path = case["note_storage_path"].as_str().unwrap_or(note_path);
            let node_id = case["node_id"].as_str().unwrap();
            let expected_text = case["expected_text"].as_str().unwrap();
            let source = serde_json::to_vec(&case["before"]).unwrap_or_else(|error| {
                panic!("{case_id}: Canvas before value must encode: {error}")
            });
            let temporary = TempTree::new();
            let (vault, app_data) = temporary.layout();
            fs::create_dir_all(vault.join("Notes"))
                .unwrap_or_else(|error| panic!("{case_id}: create Notes folder: {error}"));
            if let Some(parent) = PathBuf::from(canvas_storage_path).parent() {
                fs::create_dir_all(vault.join(parent))
                    .unwrap_or_else(|error| panic!("{case_id}: create Canvas folder: {error}"));
            }
            for untouched in case["untouched_files"].as_array().unwrap() {
                let path = untouched["path"].as_str().unwrap();
                let text = untouched["text"].as_str().unwrap();
                fs::write(vault.join(path), text.as_bytes())
                    .unwrap_or_else(|error| panic!("{case_id}: seed {path}: {error}"));
            }
            fs::write(vault.join(canvas_storage_path), &source)
                .unwrap_or_else(|error| panic!("{case_id}: seed Canvas: {error}"));

            let session = VaultSession::open(&vault, &app_data)
                .unwrap_or_else(|error| panic!("{case_id}: open fixture vault: {error}"));
            let observed = session.read(canvas_path).unwrap();
            let result = session
                .create_canvas_note_from_text_node(
                    canvas_path,
                    &observed.revision_sha256,
                    node_id,
                    note_path,
                )
                .unwrap_or_else(|error| panic!("{case_id}: create note: {error}"));

            assert_eq!(
                result.relative_path,
                PathBuf::from(note_storage_path),
                "{case_id}: returned path is normalized"
            );
            assert_eq!(
                fs::read(vault.join(note_storage_path)).unwrap(),
                expected_text.as_bytes(),
                "{case_id}: note contains the exact text-card bytes"
            );
            assert_eq!(
                result.created.read.document.as_bytes(),
                expected_text.as_bytes(),
                "{case_id}: create result contains the exact text-card bytes"
            );
            assert!(
                !result.created.operation_id.is_empty(),
                "{case_id}: create result includes its journal operation"
            );
            assert_eq!(
                fs::read(vault.join(canvas_storage_path)).unwrap(),
                source,
                "{case_id}: note creation leaves Canvas bytes unchanged"
            );
            for untouched in case["untouched_files"].as_array().unwrap() {
                let path = untouched["path"].as_str().unwrap();
                let text = untouched["text"].as_str().unwrap();
                assert_eq!(
                    fs::read(vault.join(path)).unwrap(),
                    text.as_bytes(),
                    "{case_id}: note creation leaves {path} unchanged"
                );
            }
        }
    }

    #[test]
    fn canvas_note_creation_rejects_non_canvas_source_extensions_without_mutation() {
        let temporary = TempTree::new();
        let (vault, app_data) = temporary.layout();
        let source = br#"{"nodes":[{"id":"text-1","type":"text","text":"body"}],"edges":[]}"#;
        fs::write(vault.join("Board.md"), source).unwrap();
        let session = VaultSession::open(&vault, &app_data).unwrap();
        let revision = session.read("Board.md").unwrap().revision_sha256;

        let error = session
            .create_canvas_note_from_text_node("Board.md", &revision, "text-1", "Created.md")
            .expect_err("a Markdown path must not be accepted as a Canvas source");

        assert!(matches!(
            error,
            CanvasNoteCreateError::NotCanvasFile(path) if path == *"Board.md"
        ));
        assert!(!vault.join("Created.md").exists());
        assert_eq!(fs::read(vault.join("Board.md")).unwrap(), source);
    }

    #[test]
    fn canvas_text_node_preview_returns_exact_text_and_the_source_revision() {
        let temporary = TempTree::new();
        let (vault, app_data) = temporary.layout();
        let source = b"{\"nodes\":[{\"id\":\"text-1\",\"type\":\"text\",\"text\":\"  exact\\r\\nbody\\n\"}],\"edges\":[]}\r\n";
        fs::write(vault.join("Board.canvas"), source).unwrap();
        let session = VaultSession::open(&vault, &app_data).unwrap();

        let preview = session
            .preview_canvas_text_node("Board.canvas", "text-1")
            .unwrap();

        assert_eq!(preview.relative_path, PathBuf::from("Board.canvas"));
        assert_eq!(preview.node_id, "text-1");
        assert_eq!(preview.text.as_bytes(), b"  exact\r\nbody\n");
        assert_eq!(
            preview.revision_sha256,
            session.read("Board.canvas").unwrap().revision_sha256
        );
        assert_eq!(fs::read(vault.join("Board.canvas")).unwrap(), source);
        assert!(matches!(
            session.preview_canvas_text_node("Notes/Index.md", "text-1"),
            Err(CanvasTextNodePreviewError::NotCanvasFile(path))
                if path == *"Notes/Index.md"
        ));
    }

    #[test]
    fn canvas_text_preview_and_edit_accept_uppercase_canvas_extension() {
        let temporary = TempTree::new();
        let (vault, app_data) = temporary.layout();
        let source = br#"{"nodes":[{"id":"text-1","type":"text","text":"before"}],"edges":[]}"#;
        fs::write(vault.join("Board.CANVAS"), source).unwrap();
        let session = VaultSession::open(&vault, &app_data).unwrap();

        let preview = session
            .preview_canvas_text_node("Board.CANVAS", "text-1")
            .unwrap();
        assert_eq!(preview.text, "before");

        let result = session
            .edit_canvas_text_node("Board.CANVAS", &preview.revision_sha256, "text-1", "after")
            .unwrap();

        let persisted = parse_canvas(result.read.document.as_bytes()).unwrap();
        assert_eq!(persisted.extract_text_node("text-1").unwrap(), "after");
    }

    #[test]
    fn canvas_edit_rejects_non_canvas_targets_without_mutation() {
        let temporary = TempTree::new();
        let (vault, app_data) = temporary.layout();
        let source = b"This is a Markdown file, not a Canvas.";
        fs::write(vault.join("Board.md"), source).unwrap();
        let session = VaultSession::open(&vault, &app_data).unwrap();

        let error = session
            .edit_canvas_text_node("Board.md", "unused-revision", "text-1", "changed")
            .expect_err("non-Canvas target must be rejected before reading or writing");

        assert!(matches!(
            error,
            CanvasEditError::NotCanvasFile(path) if path.as_path() == Path::new("Board.md")
        ));
        assert_eq!(fs::read(vault.join("Board.md")).unwrap(), source);
    }

    #[test]
    fn canvas_text_preview_accepts_sources_larger_than_markdown_preview_limit() {
        let temporary = TempTree::new();
        let (vault, app_data) = temporary.layout();
        let body = "x".repeat(MAX_NOTE_SOURCE_PREVIEW_BYTES);
        let source = format!(
            "{{\"nodes\":[{{\"id\":\"text-1\",\"type\":\"text\",\"text\":\"{body}\"}}],\"edges\":[]}}"
        );
        assert!(source.len() > MAX_NOTE_SOURCE_PREVIEW_BYTES);
        assert!(source.len() < MAX_CANVAS_SOURCE_BYTES);
        fs::write(vault.join("Large.canvas"), source.as_bytes()).unwrap();
        let session = VaultSession::open(&vault, &app_data).unwrap();

        let preview = session
            .preview_canvas_text_node("Large.canvas", "text-1")
            .unwrap();

        assert_eq!(preview.text, body);
        assert_eq!(
            preview.revision_sha256,
            session.read("Large.canvas").unwrap().revision_sha256
        );
    }

    #[test]
    fn oversized_canvas_preview_and_edit_fail_without_mutation() {
        let temporary = TempTree::new();
        let (vault, app_data) = temporary.layout();
        let source = vec![b'x'; MAX_CANVAS_SOURCE_BYTES + 1];
        fs::write(vault.join("Huge.canvas"), &source).unwrap();
        fs::create_dir(vault.join("Notes")).unwrap();
        let session = VaultSession::open(&vault, &app_data).unwrap();

        let preview_error = session
            .preview_canvas_text_node("Huge.canvas", "text-1")
            .expect_err("oversized Canvas preview must be rejected before parsing");
        assert!(matches!(
            preview_error,
            CanvasTextNodePreviewError::TooLarge { relative_path }
                if relative_path.as_path() == Path::new("Huge.canvas")
        ));

        let edit_error = session
            .edit_canvas_text_node("Huge.canvas", "stale-revision", "text-1", "changed")
            .expect_err("oversized Canvas edit must be rejected before parsing or writing");
        assert!(matches!(
            edit_error,
            CanvasEditError::TooLarge { relative_path }
                if relative_path.as_path() == Path::new("Huge.canvas")
        ));
        assert_eq!(fs::read(vault.join("Huge.canvas")).unwrap(), source);

        let note_create_error = session
            .create_canvas_note_from_text_node(
                "Huge.canvas",
                "stale-revision",
                "text-1",
                "Notes/Created.md",
            )
            .expect_err("oversized Canvas note creation must fail before reading or writing it");
        assert!(matches!(
            note_create_error,
            CanvasNoteCreateError::TooLarge { relative_path }
                if relative_path.as_path() == Path::new("Huge.canvas")
        ));
        assert!(!vault.join("Notes/Created.md").exists());
    }

    #[test]
    fn canvas_edit_rejects_an_encoded_result_over_the_source_limit_without_mutation() {
        let temporary = TempTree::new();
        let (vault, app_data) = temporary.layout();
        let source = br#"{"nodes":[{"id":"text-1","type":"text","text":"before"}],"edges":[]}"#;
        fs::write(vault.join("Board.canvas"), source).unwrap();
        let session = VaultSession::open(&vault, &app_data).unwrap();
        let preview = session
            .preview_canvas_text_node("Board.canvas", "text-1")
            .unwrap();
        let oversized_text = "x".repeat(MAX_CANVAS_SOURCE_BYTES);

        let error = session
            .edit_canvas_text_node(
                "Board.canvas",
                &preview.revision_sha256,
                "text-1",
                &oversized_text,
            )
            .expect_err("encoded Canvas over the source bound must be rejected before writing");

        assert!(matches!(
            error,
            CanvasEditError::TooLarge { relative_path }
                if relative_path.as_path() == Path::new("Board.canvas")
        ));
        assert_eq!(fs::read(vault.join("Board.canvas")).unwrap(), source);
    }

    #[test]
    fn stale_canvas_revision_rejects_note_creation_before_publishing() {
        let fixture: Value = serde_json::from_str(C06_TEXT_CARD_VAULT_FIXTURE)
            .expect("C06.1 vault fixture must be valid JSON");
        for case in fixture["stale_creations"]
            .as_array()
            .expect("C06.1 fixture must contain stale note creations")
        {
            let case_id = case["id"].as_str().unwrap();
            let canvas_path = case["canvas_path"].as_str().unwrap();
            let note_path = case["note_path"].as_str().unwrap();
            let node_id = case["node_id"].as_str().unwrap();
            let source = serde_json::to_vec(&case["before"]).unwrap();
            let external_bytes = serde_json::to_vec(&case["external_after"]).unwrap();
            let temporary = TempTree::new();
            let (vault, app_data) = temporary.layout();
            fs::create_dir_all(vault.join("Notes"))
                .unwrap_or_else(|error| panic!("{case_id}: create Notes folder: {error}"));
            fs::write(vault.join(canvas_path), &source)
                .unwrap_or_else(|error| panic!("{case_id}: seed Canvas: {error}"));
            let session = VaultSession::open(&vault, &app_data)
                .unwrap_or_else(|error| panic!("{case_id}: open fixture vault: {error}"));
            let observed = session.read(canvas_path).unwrap();
            fs::write(vault.join(canvas_path), &external_bytes)
                .unwrap_or_else(|error| panic!("{case_id}: simulate external edit: {error}"));
            let external_revision = session.read(canvas_path).unwrap().revision_sha256;

            let error = session
                .create_canvas_note_from_text_node(
                    canvas_path,
                    &observed.revision_sha256,
                    node_id,
                    note_path,
                )
                .expect_err("stale Canvas revision must reject note creation");
            match error {
                CanvasNoteCreateError::StaleRevision {
                    relative_path,
                    expected_revision,
                    current_revision,
                } => {
                    assert_eq!(relative_path, PathBuf::from(canvas_path), "{case_id}: path");
                    assert_eq!(
                        expected_revision, observed.revision_sha256,
                        "{case_id}: observed revision"
                    );
                    assert_eq!(
                        current_revision, external_revision,
                        "{case_id}: current revision"
                    );
                }
                other => panic!("{case_id}: expected stale revision, received {other:?}"),
            }
            assert_eq!(
                fs::read(vault.join(canvas_path)).unwrap(),
                external_bytes,
                "{case_id}: external Canvas bytes remain authoritative"
            );
            assert!(
                !vault.join(note_path).exists(),
                "{case_id}: stale Canvas must not create the note"
            );
        }
    }

    #[test]
    fn invalid_canvas_text_cards_do_not_create_notes() {
        let fixture: Value = serde_json::from_str(C06_TEXT_CARD_VAULT_FIXTURE)
            .expect("C06.1 vault fixture must be valid JSON");
        for case in fixture["invalid_creations"]
            .as_array()
            .expect("C06.1 fixture must contain invalid note creations")
        {
            let case_id = case["id"].as_str().unwrap();
            let canvas_path = case["canvas_path"].as_str().unwrap();
            let note_path = case["note_path"].as_str().unwrap();
            let node_id = case["node_id"].as_str().unwrap();
            let source = serde_json::to_vec(&case["before"]).unwrap();
            let temporary = TempTree::new();
            let (vault, app_data) = temporary.layout();
            fs::create_dir_all(vault.join("Notes"))
                .unwrap_or_else(|error| panic!("{case_id}: create Notes folder: {error}"));
            fs::write(vault.join(canvas_path), &source)
                .unwrap_or_else(|error| panic!("{case_id}: seed Canvas: {error}"));
            let session = VaultSession::open(&vault, &app_data)
                .unwrap_or_else(|error| panic!("{case_id}: open fixture vault: {error}"));
            let observed = session.read(canvas_path).unwrap();
            let error = session
                .create_canvas_note_from_text_node(
                    canvas_path,
                    &observed.revision_sha256,
                    node_id,
                    note_path,
                )
                .expect_err("invalid Canvas text node must reject note creation");

            let matches_expected = match case["error"].as_str().unwrap() {
                "node_not_found" => matches!(
                    &error,
                    CanvasNoteCreateError::Canvas(CanvasError::NodeNotFound(_))
                ),
                "ambiguous_node_id" => matches!(
                    &error,
                    CanvasNoteCreateError::Canvas(CanvasError::AmbiguousNodeId(_))
                ),
                "not_text_node" => matches!(
                    &error,
                    CanvasNoteCreateError::Canvas(CanvasError::NotTextNode(_))
                ),
                "text_content_unavailable" => matches!(
                    &error,
                    CanvasNoteCreateError::Canvas(CanvasError::TextContentUnavailable(_))
                ),
                other => panic!("{case_id}: unsupported expected error {other}"),
            };
            assert!(matches_expected, "{case_id}: received {error:?}");
            assert_eq!(
                fs::read(vault.join(canvas_path)).unwrap(),
                source,
                "{case_id}: invalid extraction leaves Canvas bytes unchanged"
            );
            assert!(
                !vault.join(note_path).exists(),
                "{case_id}: invalid extraction must not create the note"
            );
        }
    }

    #[test]
    fn existing_note_destination_is_preserved_and_creation_conflict_is_typed() {
        let fixture: Value = serde_json::from_str(C06_TEXT_CARD_VAULT_FIXTURE)
            .expect("C06.1 vault fixture must be valid JSON");
        for case in fixture["destination_conflicts"]
            .as_array()
            .expect("C06.1 fixture must contain destination conflicts")
        {
            let case_id = case["id"].as_str().unwrap();
            let canvas_path = case["canvas_path"].as_str().unwrap();
            let note_path = case["note_path"].as_str().unwrap();
            let node_id = case["node_id"].as_str().unwrap();
            let existing_text = case["existing_note_text"].as_str().unwrap();
            let expected_incoming_text = case["expected_incoming_text"].as_str().unwrap();
            let source = serde_json::to_vec(&case["before"]).unwrap();
            let temporary = TempTree::new();
            let (vault, app_data) = temporary.layout();
            fs::create_dir_all(vault.join("Notes"))
                .unwrap_or_else(|error| panic!("{case_id}: create Notes folder: {error}"));
            fs::write(vault.join(canvas_path), &source)
                .unwrap_or_else(|error| panic!("{case_id}: seed Canvas: {error}"));
            fs::write(vault.join(note_path), existing_text.as_bytes())
                .unwrap_or_else(|error| panic!("{case_id}: seed existing note: {error}"));
            let session = VaultSession::open(&vault, &app_data)
                .unwrap_or_else(|error| panic!("{case_id}: open fixture vault: {error}"));
            let observed = session.read(canvas_path).unwrap();

            let error = session
                .create_canvas_note_from_text_node(
                    canvas_path,
                    &observed.revision_sha256,
                    node_id,
                    note_path,
                )
                .expect_err("existing note must reject create-only publication");
            let preserved_path = match error {
                CanvasNoteCreateError::Vault(VaultError::CreateDestinationExists {
                    relative_path,
                    preserved_path,
                }) => {
                    assert_eq!(relative_path, PathBuf::from(note_path), "{case_id}: target");
                    preserved_path
                }
                other => panic!("{case_id}: expected create conflict, received {other:?}"),
            };

            assert_eq!(
                fs::read(vault.join(note_path)).unwrap(),
                existing_text.as_bytes(),
                "{case_id}: existing note bytes are never overwritten"
            );
            assert_eq!(
                fs::read(preserved_path).unwrap(),
                expected_incoming_text.as_bytes(),
                "{case_id}: rejected incoming note is preserved"
            );
            assert_eq!(
                fs::read(vault.join(canvas_path)).unwrap(),
                source,
                "{case_id}: conflict leaves Canvas bytes unchanged"
            );
        }
    }

    #[test]
    fn unsafe_and_missing_note_destinations_fail_without_creating_paths() {
        let fixture: Value = serde_json::from_str(C06_TEXT_CARD_VAULT_FIXTURE)
            .expect("C06.1 vault fixture must be valid JSON");
        for case in fixture["unsafe_note_paths"]
            .as_array()
            .expect("C06.1 fixture must contain unsafe note paths")
        {
            let case_id = case["id"].as_str().unwrap();
            let canvas_path = case["canvas_path"].as_str().unwrap();
            let note_path = case["note_path"].as_str().unwrap();
            let expected_outside_path = case["expected_outside_path"].as_str().unwrap();
            let source = serde_json::to_vec(&case["before"]).unwrap();
            let temporary = TempTree::new();
            let (vault, app_data) = temporary.layout();
            fs::write(vault.join(canvas_path), &source)
                .unwrap_or_else(|error| panic!("{case_id}: seed Canvas: {error}"));
            let session = VaultSession::open(&vault, &app_data).unwrap();
            let observed = session.read(canvas_path).unwrap();
            let error = session
                .create_canvas_note_from_text_node(
                    canvas_path,
                    &observed.revision_sha256,
                    case["node_id"].as_str().unwrap(),
                    note_path,
                )
                .expect_err("unsafe note path must be rejected");
            assert!(
                matches!(
                    &error,
                    CanvasNoteCreateError::Vault(VaultError::InvalidPath)
                ),
                "{case_id}: expected an invalid-path error, received {error:?}"
            );
            assert!(
                !temporary.0.join(expected_outside_path).exists(),
                "{case_id}: path traversal must not write outside the vault"
            );
        }

        for case in fixture["missing_parent_creations"]
            .as_array()
            .expect("C06.1 fixture must contain missing-parent note paths")
        {
            let case_id = case["id"].as_str().unwrap();
            let canvas_path = case["canvas_path"].as_str().unwrap();
            let note_path = case["note_path"].as_str().unwrap();
            let source = serde_json::to_vec(&case["before"]).unwrap();
            let temporary = TempTree::new();
            let (vault, app_data) = temporary.layout();
            fs::write(vault.join(canvas_path), &source)
                .unwrap_or_else(|error| panic!("{case_id}: seed Canvas: {error}"));
            let session = VaultSession::open(&vault, &app_data).unwrap();
            let observed = session.read(canvas_path).unwrap();
            let error = session
                .create_canvas_note_from_text_node(
                    canvas_path,
                    &observed.revision_sha256,
                    case["node_id"].as_str().unwrap(),
                    note_path,
                )
                .expect_err("missing parent must reject note creation");
            assert!(
                matches!(&error, CanvasNoteCreateError::Vault(_)),
                "{case_id}: expected a vault creation error, received {error:?}"
            );
            assert!(
                !vault.join("Missing").exists(),
                "{case_id}: creation must not create parent directories"
            );
        }
    }

    #[test]
    fn non_markdown_note_destinations_are_rejected_without_mutation() {
        let fixture: Value = serde_json::from_str(C06_TEXT_CARD_VAULT_FIXTURE)
            .expect("C06.1 vault fixture must be valid JSON");
        for case in fixture["invalid_note_extensions"]
            .as_array()
            .expect("C06.1 fixture must contain invalid note extensions")
        {
            let case_id = case["id"].as_str().unwrap();
            let canvas_path = case["canvas_path"].as_str().unwrap();
            let note_path = case["note_path"].as_str().unwrap();
            let node_id = case["node_id"].as_str().unwrap();
            let source = serde_json::to_vec(&case["before"]).unwrap();
            let temporary = TempTree::new();
            let (vault, app_data) = temporary.layout();
            fs::create_dir_all(vault.join("Notes"))
                .unwrap_or_else(|error| panic!("{case_id}: create Notes folder: {error}"));
            fs::write(vault.join(canvas_path), &source)
                .unwrap_or_else(|error| panic!("{case_id}: seed Canvas: {error}"));
            let session = VaultSession::open(&vault, &app_data)
                .unwrap_or_else(|error| panic!("{case_id}: open fixture vault: {error}"));
            let observed = session.read(canvas_path).unwrap();

            let error = session
                .create_canvas_note_from_text_node(
                    canvas_path,
                    &observed.revision_sha256,
                    node_id,
                    note_path,
                )
                .expect_err("non-Markdown destination must reject note creation");
            match error {
                CanvasNoteCreateError::Vault(VaultError::NotMarkdownNote(path)) => {
                    assert_eq!(path, PathBuf::from(note_path), "{case_id}: rejected path");
                }
                other => panic!("{case_id}: expected non-Markdown error, received {other:?}"),
            }

            assert!(
                !vault.join(note_path).exists(),
                "{case_id}: non-Markdown destination must not be created"
            );
            assert_eq!(
                fs::read(vault.join(canvas_path)).unwrap(),
                source,
                "{case_id}: rejected destination leaves Canvas bytes unchanged"
            );
        }
    }

    #[test]
    fn malformed_and_unsafe_canvas_paths_fail_without_writing() {
        let fixture: Value = serde_json::from_str(C06_TEXT_CARD_VAULT_FIXTURE)
            .expect("C06.1 vault edit fixture must be valid JSON");

        for case in fixture["malformed_documents"]
            .as_array()
            .expect("C06.1 fixture must contain malformed documents")
        {
            let case_id = case["id"].as_str().expect("malformed case must have an id");
            let canvas_path = case["canvas_path"].as_str().unwrap();
            let source = case["source"].as_str().unwrap().as_bytes().to_vec();
            let temporary = TempTree::new();
            let (vault, app_data) = temporary.layout();
            fs::write(vault.join(canvas_path), &source)
                .unwrap_or_else(|error| panic!("{case_id}: seed malformed Canvas: {error}"));
            let session = VaultSession::open(&vault, &app_data)
                .unwrap_or_else(|error| panic!("{case_id}: open fixture vault: {error}"));
            let observed = session.read(canvas_path).unwrap();
            let error = session
                .edit_canvas_text_node(canvas_path, &observed.revision_sha256, "text-1", "changed")
                .expect_err("malformed Canvas document must be rejected");
            let expected_error_matches = match case["error"].as_str().unwrap() {
                "malformed_json" => matches!(
                    &error,
                    CanvasEditError::Canvas(CanvasError::MalformedJson(_))
                ),
                "invalid_document_shape" => matches!(
                    &error,
                    CanvasEditError::Canvas(CanvasError::InvalidDocumentShape)
                ),
                other => panic!("{case_id}: unsupported error fixture {other}"),
            };
            assert!(expected_error_matches, "{case_id}: received {error:?}");
            assert_eq!(
                fs::read(vault.join(canvas_path)).unwrap(),
                source,
                "{case_id}: malformed Canvas bytes must remain unchanged"
            );
            assert!(!vault.join("Notes/Created.md").exists());

            let create_error = session
                .create_canvas_note_from_text_node(
                    canvas_path,
                    &observed.revision_sha256,
                    "text-1",
                    "Notes/Created.md",
                )
                .expect_err("malformed Canvas must reject note creation");
            let expected_create_error_matches = match case["error"].as_str().unwrap() {
                "malformed_json" => matches!(
                    &create_error,
                    CanvasNoteCreateError::Canvas(CanvasError::MalformedJson(_))
                ),
                "invalid_document_shape" => matches!(
                    &create_error,
                    CanvasNoteCreateError::Canvas(CanvasError::InvalidDocumentShape)
                ),
                other => panic!("{case_id}: unsupported expected error {other}"),
            };
            assert!(
                expected_create_error_matches,
                "{case_id}: received {create_error:?}"
            );
            assert!(!vault.join("Notes/Created.md").exists());
        }

        let temporary = TempTree::new();
        let (vault, app_data) = temporary.layout();
        let session = VaultSession::open(&vault, &app_data).unwrap();
        for case in fixture["unsafe_paths"]
            .as_array()
            .expect("C06.1 fixture must contain unsafe paths")
        {
            let case_id = case["id"]
                .as_str()
                .expect("unsafe path case must have an id");
            let expected_error = case["error"].as_str().unwrap();
            let error = session
                .edit_canvas_text_node(
                    case["canvas_path"].as_str().unwrap(),
                    "observed-revision",
                    "text-1",
                    "changed",
                )
                .expect_err("outside-vault Canvas path must be rejected");
            let expected_error_matches = match expected_error {
                "invalid_path" => matches!(&error, CanvasEditError::Vault(VaultError::InvalidPath)),
                other => panic!("{case_id}: unsupported error fixture {other}"),
            };
            assert!(expected_error_matches, "{case_id}: received {error:?}");
            assert!(!vault.join("Notes/Created.md").exists());

            let create_error = session
                .create_canvas_note_from_text_node(
                    case["canvas_path"].as_str().unwrap(),
                    "observed-revision",
                    "text-1",
                    "Notes/Created.md",
                )
                .expect_err("outside-vault Canvas path must reject note creation");
            assert!(
                matches!(
                    &create_error,
                    CanvasNoteCreateError::Vault(VaultError::InvalidPath)
                ),
                "{case_id}: expected invalid path, received {create_error:?}"
            );
            assert!(!vault.join("Notes/Created.md").exists());
        }
    }

    #[test]
    fn session_exposes_snapshot_bound_rename_and_refreshes_listing_explicitly() {
        let temporary = TempTree::new();
        let (vault, app_data) = temporary.layout();
        fs::write(vault.join("Old.md"), b"# Old\r\n").unwrap();
        fs::write(vault.join("Index.md"), b"[[Old]]\r\n").unwrap();

        let mut session = VaultSession::open(&vault, &app_data).unwrap();
        assert_eq!(
            session.rename_recovery_report(),
            &VaultRenameRecoveryReport::default()
        );
        assert_eq!(
            session.write_recovery_report(),
            &VaultWriteRecoveryReport::default()
        );
        let preview = session.build_rename_preview("Old.md", "New.md").unwrap();
        let result = session.apply_rename_preview(&preview).unwrap();

        assert_eq!(result.updated_references, 1);
        assert_eq!(result.read.document.as_bytes(), b"# Old\r\n");
        assert_eq!(fs::read(vault.join("Index.md")).unwrap(), b"[[New]]\r\n");
        assert!(
            session
                .entries()
                .iter()
                .any(|entry| entry.relative_path == *"Old.md")
        );

        session.refresh_entries().unwrap();
        assert!(
            session
                .entries()
                .iter()
                .any(|entry| entry.relative_path == *"New.md")
        );
        assert!(
            !session
                .entries()
                .iter()
                .any(|entry| entry.relative_path == *"Old.md")
        );
    }

    #[test]
    fn opening_session_recovers_interrupted_rename_before_scanning_notes() {
        let temporary = TempTree::new();
        let (vault, app_data) = temporary.layout();
        let original = b"# Existing\r\n";
        fs::write(vault.join("Old.md"), original).unwrap();
        let before_revision = VaultRoot::open(&vault)
            .unwrap()
            .read("Old.md")
            .unwrap()
            .revision_sha256;

        let operation_id = "startup-recovery";
        let before_file = format!("{operation_id}-rename-before-0.bin");
        let recovery = app_data.join("recovery");
        fs::create_dir_all(&recovery).unwrap();
        fs::write(recovery.join(&before_file), original).unwrap();
        let after_revision = "a".repeat(64);
        let manifest = format!(
            "{{\"schema_version\":2,\"id\":\"{operation_id}\",\"operation\":\"rename\",\"state\":\"prepared\",\"paths\":[\"Old.md\",\"New.md\"],\"old_path\":\"Old.md\",\"new_path\":\"New.md\",\"plan_id\":\"seeded-plan\",\"case_only\":false,\"temporary_path\":null,\"files\":[{{\"source_path\":\"Old.md\",\"target_path\":\"New.md\",\"before_revision\":\"{before_revision}\",\"after_revision\":\"{after_revision}\",\"before_file\":\"{before_file}\"}}],\"recorded_at\":\"2026-10-08T00:00:00Z\",\"error\":null}}\n"
        );
        fs::write(app_data.join("journal.jsonl"), manifest).unwrap();

        let session = VaultSession::open(&vault, &app_data).unwrap();

        assert_eq!(
            session.rename_recovery_report().recovered_operations,
            vec![operation_id]
        );
        assert!(session.rename_recovery_report().needs_attention.is_empty());
        assert_eq!(fs::read(vault.join("Old.md")).unwrap(), original);
        assert!(!vault.join("New.md").exists());
        assert!(
            session
                .entries()
                .iter()
                .any(|entry| entry.relative_path == *"Old.md")
        );
    }

    #[test]
    fn opening_session_recovers_interrupted_write_before_scanning_notes() {
        let temporary = TempTree::new();
        let (vault, app_data) = temporary.layout();
        fs::create_dir(vault.join("Notes")).unwrap();
        let relative_path = "Notes/Prepared.md";
        let previous = b"\xef\xbb\xbfstatus: old\r\n";
        let incoming = b"\xef\xbb\xbfstatus: recovered\r\n";
        fs::write(vault.join(relative_path), previous).unwrap();
        let expected_revision = VaultRoot::open(&vault)
            .unwrap()
            .read(relative_path)
            .unwrap()
            .revision_sha256;
        let seed_path = "Notes/IncomingSeed";
        fs::write(vault.join(seed_path), incoming).unwrap();
        let next_revision = VaultRoot::open(&vault)
            .unwrap()
            .read(seed_path)
            .unwrap()
            .revision_sha256;
        fs::remove_file(vault.join(seed_path)).unwrap();

        let operation_id = "123-456-0";
        let recovery = app_data.join("recovery");
        fs::create_dir(&recovery).unwrap();
        fs::write(
            recovery.join(format!("{operation_id}-previous.bin")),
            previous,
        )
        .unwrap();
        fs::write(
            recovery.join(format!("{operation_id}-previous.json")),
            format!(
                "{{\"id\":\"{operation_id}-previous\",\"relative_path\":\"{relative_path}\",\"revision\":\"{expected_revision}\",\"bytes\":{},\"path\":\"ignored\",\"captured_at\":\"1\",\"expected_revision\":\"{expected_revision}\",\"current_revision\":\"{expected_revision}\"}}\n",
                previous.len()
            ),
        )
        .unwrap();
        fs::write(
            recovery.join(format!("{operation_id}-incoming.bin")),
            incoming,
        )
        .unwrap();
        fs::write(
            recovery.join(format!("{operation_id}-incoming.json")),
            format!(
                "{{\"id\":\"{operation_id}-incoming\",\"relative_path\":\"{relative_path}\",\"revision\":\"{next_revision}\",\"bytes\":{},\"path\":\"ignored\",\"captured_at\":\"1\",\"expected_revision\":\"{expected_revision}\",\"current_revision\":\"{expected_revision}\"}}\n",
                incoming.len()
            ),
        )
        .unwrap();
        fs::write(
            app_data.join("journal.jsonl"),
            format!(
                "{{\"id\":\"{operation_id}\",\"operation\":\"write\",\"state\":\"prepared\",\"relative_path\":\"{relative_path}\",\"expected_revision\":\"{expected_revision}\",\"next_revision\":\"{next_revision}\",\"recorded_at\":\"1\",\"error\":null}}\n"
            ),
        )
        .unwrap();

        let session = VaultSession::open(&vault, &app_data).unwrap();

        assert_eq!(
            session.write_recovery_report().recovered_operations,
            vec![operation_id.to_owned()]
        );
        assert!(session.write_recovery_report().needs_attention.is_empty());
        assert_eq!(
            session.read(relative_path).unwrap().document.as_bytes(),
            incoming
        );
        assert!(
            session
                .entries()
                .iter()
                .any(|entry| entry.relative_path == *relative_path)
        );
    }
}
