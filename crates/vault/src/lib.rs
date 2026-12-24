//! Source-preserving vault reads and revision-bound rename previews.

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{
    Dir as CapabilityDir, File as CapabilityFile, OpenOptions as CapabilityOpenOptions,
};
use image::{ImageFormat, ImageReader, Limits as ImageLimits};
pub use openobsidian_doc::{
    AppearanceMode, AppearanceSettings, CorePluginsSettings, DailyNoteSettings, HotkeyBinding,
    HotkeysSettings, LinkKind, LinkReference, LinkRenameAction, LinkResolution,
    LinkResolutionStatus, LinkSubpathSlice, LinkSubpathStatus, MarkdownPreviewAnalysis,
    MarkdownPreviewDisposition, MarkdownUnsupportedSyntax, MergeConflict, MergeStatus,
    TemplateSettings, ThreeWayMergeResult, TransclusionBlockReason, TransclusionGuard,
    analyze_markdown_preview,
};
use openobsidian_doc::{
    LinkRenamePlan, LinkRenamePlanError, MAX_NOTE_TRANSCLUSION_SOURCE_BYTES, MarkdownSource,
    RawDocument, RenamePlanFile, build_link_rename_plan, guard_note_transclusion, resolve_link,
    resolve_link_with_sources, resolve_link_with_subpath_statuses, slice_markdown_subpath,
    three_way_merge_bytes,
};
use same_file::Handle as SameFileHandle;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Cursor, Read as IoRead, Write as IoWrite};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// Maximum source bytes returned by a read-only note preview.
pub const MAX_NOTE_SOURCE_PREVIEW_BYTES: usize = 16 * 1024;

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("vault root is unavailable: {0}")]
    Root(#[from] std::io::Error),
    #[error("vault paths must be non-empty and relative")]
    InvalidPath,
    #[error("vault path uses a Windows-reserved name: {0}")]
    WindowsReservedPath(PathBuf),
    #[error("vault path escapes the selected root: {0}")]
    OutsideRoot(PathBuf),
    #[error("vault entry is not a regular file: {0}")]
    NotAFile(PathBuf),
    #[error("vault path traverses a symbolic link: {0}")]
    Symlink(PathBuf),
    #[error("vault contains an unsupported filesystem entry: {0}")]
    UnsupportedEntry(PathBuf),
    #[error("vault changed while its rename preview was being prepared")]
    SnapshotChanged,
    #[error("vault changed while link resolutions were being prepared")]
    LinkResolutionSnapshotChanged,
    #[error("note transclusion source exceeds the 512 KiB limit: {0}")]
    TransclusionSourceTooLarge(PathBuf),
    #[error("link reference is not an embed")]
    NotEmbedReference,
    #[error("vault path is not a Markdown note: {0}")]
    NotMarkdownNote(PathBuf),
    #[error("Markdown note is not valid UTF-8: {0}")]
    InvalidMarkdownNote(PathBuf),
    #[error("rename preview is stale; prepare it again before applying")]
    StaleRenamePreview,
    #[error("application data directory is invalid or inside the vault: {0}")]
    InvalidDataDirectory(PathBuf),
    #[error("history record is invalid or unsafe: {0}")]
    InvalidHistoryRecord(PathBuf),
    #[error(
        "revision conflict for {relative_path}; incoming bytes were preserved at {preserved_path}"
    )]
    RevisionConflict {
        relative_path: PathBuf,
        expected_revision: Option<String>,
        current_revision: Option<String>,
        preserved_path: PathBuf,
    },
    #[error("vault entry {relative_path} changed since it was read; reload before retrying")]
    StaleRevision {
        relative_path: PathBuf,
        expected_revision: String,
        current_revision: String,
    },
    #[error(
        "create destination already exists at {relative_path}; incoming bytes were preserved at {preserved_path}"
    )]
    CreateDestinationExists {
        relative_path: PathBuf,
        preserved_path: PathBuf,
    },
    #[error("write for {relative_path} needs recovery: {reason}")]
    RecoveryRequired {
        relative_path: PathBuf,
        reason: String,
    },
    #[error("could not write vault entry {relative_path}: {source}")]
    WriteFailed {
        relative_path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("rename destination already exists: {0}")]
    RenameDestinationExists(PathBuf),
    #[error("rename transaction for {old_path} to {new_path} needs recovery: {reason}")]
    RenameTransactionRecoveryRequired {
        old_path: PathBuf,
        new_path: PathBuf,
        reason: String,
    },
    #[error("could not append transaction journal: {0}")]
    Journal(#[source] io::Error),
    #[error(transparent)]
    RenamePlan(#[from] LinkRenamePlanError),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultEntry {
    pub relative_path: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultRead {
    pub document: RawDocument,
    pub revision_sha256: String,
}

/// A bounded prefix of a note source. A revision is available only when the prefix
/// contains the complete file and can safely identify the bytes used by an edit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultReadPreview {
    pub source: RawDocument,
    pub total_size_bytes: u64,
    pub truncated: bool,
    pub revision_sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VaultSnapshotEntryKind {
    File,
    Symlink,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultSnapshotEntry {
    pub relative_path: PathBuf,
    pub kind: VaultSnapshotEntryKind,
    pub size_bytes: u64,
    pub revision_sha256: String,
    pub symlink_target: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultSnapshot {
    pub entries: Vec<VaultSnapshotEntry>,
    pub revision_sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultRenamePreview {
    pub plan: LinkRenamePlan,
    pub snapshot_sha256: String,
    pub plan_id: String,
}

/// A source reference and its read-only resolution against one stable vault snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultLinkResolution {
    pub reference: LinkReference,
    pub resolution: LinkResolution,
}

/// A raster attachment decoded through bounded reads from a stable vault snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultInlineImage {
    pub revision_sha256: String,
    pub width: u32,
    pub height: u32,
    pub rgba_bytes: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VaultNoteEmbedDisposition {
    NotRendered,
    Blocked(TransclusionBlockReason),
    Included(TransclusionGuard),
    Attachment(VaultInlineImage),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultNoteEmbedResolution {
    pub reference: LinkReference,
    pub resolution: LinkResolution,
    pub slice: Option<LinkSubpathSlice>,
    pub disposition: VaultNoteEmbedDisposition,
    pub snapshot_sha256: String,
}

/// A resolved note embed and any nested note embeds found in its selected source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultNoteEmbedNode {
    pub resolution: VaultNoteEmbedResolution,
    pub children: Vec<Self>,
    pub omitted_children: bool,
}

/// Snapshot-bound transclusions discovered in one Markdown note.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultNoteEmbedReport {
    pub embeds: Vec<VaultNoteEmbedNode>,
    pub truncated: bool,
    pub snapshot_sha256: String,
}

const MAX_NOTE_TRANSCLUSION_TREE_NODES: usize = 32;
const MAX_INLINE_IMAGE_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_INLINE_IMAGE_DIMENSION: u32 = 4096;
const MAX_INLINE_IMAGE_PIXELS: u64 = 4_194_304;
const MAX_INLINE_IMAGE_DECODER_ALLOCATION: u64 = 64 * 1024 * 1024;
const MAX_REPORT_INLINE_IMAGES: usize = 8;
const MAX_REPORT_INLINE_IMAGE_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_REPORT_INLINE_IMAGE_PIXELS: u64 = 8_388_608;

#[derive(Clone, Copy, Debug)]
struct InlineImageBudget {
    remaining_images: usize,
    remaining_source_bytes: u64,
    remaining_pixels: u64,
}

struct NoteEmbedTreeBudget<'a> {
    expected_snapshot: &'a str,
    remaining_nodes: usize,
    image_budget: InlineImageBudget,
}

impl InlineImageBudget {
    fn single() -> Self {
        Self {
            remaining_images: 1,
            remaining_source_bytes: MAX_INLINE_IMAGE_SOURCE_BYTES,
            remaining_pixels: MAX_INLINE_IMAGE_PIXELS,
        }
    }

    fn for_report() -> Self {
        Self {
            remaining_images: MAX_REPORT_INLINE_IMAGES,
            remaining_source_bytes: MAX_REPORT_INLINE_IMAGE_SOURCE_BYTES,
            remaining_pixels: MAX_REPORT_INLINE_IMAGE_PIXELS,
        }
    }
}

fn inline_image_format(path: &Path) -> Option<ImageFormat> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "bmp" => Some(ImageFormat::Bmp),
        "gif" => Some(ImageFormat::Gif),
        "ico" => Some(ImageFormat::Ico),
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "png" => Some(ImageFormat::Png),
        "webp" => Some(ImageFormat::WebP),
        _ => None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultWriteRequest {
    pub relative_path: PathBuf,
    pub expected_revision_sha256: Option<String>,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultWriteResult {
    pub read: VaultRead,
    pub operation_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultCreateRequest {
    pub relative_path: PathBuf,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultCreateResult {
    pub read: VaultRead,
    pub operation_id: String,
}

pub(crate) struct CreateTemporaryCleanup<'a> {
    pub(crate) parent: &'a CapabilityDir,
    pub(crate) temporary_name: &'a OsStr,
    pub(crate) target_name: &'a OsStr,
    pub(crate) relative_path: &'a Path,
    pub(crate) expected_revision: &'a str,
    pub(crate) require_target_link: bool,
    pub(crate) expected_file: Option<&'a SameFileHandle>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultMergeWriteResult {
    pub merge: ThreeWayMergeResult,
    pub written: Option<VaultWriteResult>,
    pub preserved_incoming_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct VaultStore {
    root: VaultRoot,
    app_data_root: PathBuf,
    #[cfg(test)]
    fail_before_temp_write: bool,
    #[cfg(test)]
    fail_before_replace: bool,
    #[cfg(test)]
    fail_committed_journal: bool,
    #[cfg(test)]
    fail_rollback_replace: bool,
    #[cfg(test)]
    fail_rename_committed_journal: bool,
    #[cfg(test)]
    fail_replace_path: Option<PathBuf>,
    #[cfg(test)]
    external_change_on_failure: Option<(PathBuf, Vec<u8>)>,
    #[cfg(test)]
    create_race_bytes: Option<Vec<u8>>,
    #[cfg(test)]
    replace_create_temporary_before_link: Option<Vec<u8>>,
    #[cfg(test)]
    fail_create_link: bool,
    #[cfg(test)]
    fail_create_write_after_bytes: Option<usize>,
    #[cfg(test)]
    fail_create_committed_journal: bool,
    #[cfg(test)]
    fail_create_temporary_cleanup: bool,
}

mod configuration;
mod export;
mod history;
mod inventory;
mod rename_transaction;
mod trash;
mod watcher;
mod write_recovery;
pub use configuration::{
    VaultConfiguration, VaultConfigurationFile, VaultStyleAsset, VaultStyleAssetKind,
};
pub use export::{
    MAX_VAULT_EXPORT_FILE_BYTES, MAX_VAULT_EXPORT_FILES, MAX_VAULT_EXPORT_LISTED_SKIPS,
    MAX_VAULT_EXPORT_TOTAL_BYTES, VaultExportEntry, VaultExportFailure, VaultExportLimits,
    VaultExportPreview, VaultExportResult, VaultExportSkip, VaultExportSkipReason,
};
pub use history::{
    VaultConflictAction, VaultConflictRead, VaultConflictResolution, VaultHistoryCapStatus,
    VaultHistoryCleanup, VaultHistoryKind, VaultHistoryPlan, VaultHistoryPolicy,
    VaultHistoryRecord, plan_history_retention,
};
pub use inventory::{
    MAX_VAULT_CONFIGURATION_FILE_BYTES, MAX_VAULT_INVENTORY_COMPONENT_WALKS,
    MAX_VAULT_INVENTORY_ENTRIES, MAX_VAULT_INVENTORY_FILE_ROWS, MAX_VAULT_INVENTORY_PATH_BYTES,
    VaultBoundedRead, VaultFileInventory, VaultFileStat,
};
pub use rename_transaction::{
    VaultRenameRecoveryIssue, VaultRenameRecoveryReport, VaultRenameResult,
};
pub use trash::{VAULT_TRASH_DIRECTORY, VaultTrashResult};
pub use watcher::{
    VaultWatchError, VaultWatchEventBatch, VaultWatchEventKind, VaultWatchHint, VaultWatchPoll,
    VaultWatcher,
};
pub use write_recovery::{VaultWriteRecoveryIssue, VaultWriteRecoveryReport};

#[derive(Clone, Debug)]
pub struct VaultRoot {
    canonical_root: PathBuf,
    capability_root: Arc<CapabilityDir>,
}

impl VaultRoot {
    /// Opens an existing vault without modifying it.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, VaultError> {
        let canonical_root = fs::canonicalize(root)?;
        if !canonical_root.is_dir() {
            return Err(VaultError::NotAFile(canonical_root));
        }
        let capability_root =
            CapabilityDir::open_ambient_dir(&canonical_root, cap_std::ambient_authority())?;
        Ok(Self {
            canonical_root,
            capability_root: Arc::new(capability_root),
        })
    }

    pub fn scan_markdown(&self) -> Result<Vec<VaultEntry>, VaultError> {
        let mut entries = Vec::new();
        scan_directory(&self.canonical_root, &self.canonical_root, &mut entries)?;
        entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        Ok(entries)
    }

    /// Returns the canonical path of the opened vault root.
    pub fn path(&self) -> &Path {
        &self.canonical_root
    }

    /// Resolves an existing regular file beneath the vault without following symlinks.
    pub fn resolve_regular_file_path(
        &self,
        relative_path: impl AsRef<Path>,
    ) -> Result<PathBuf, VaultError> {
        self.resolve_vault_path(relative_path.as_ref(), false)
    }

    pub fn read(&self, relative_path: impl AsRef<Path>) -> Result<VaultRead, VaultError> {
        let relative_path = relative_path.as_ref();
        let canonical = self.resolve_vault_path(relative_path, false)?;
        let bytes = fs::read(canonical)?;
        let revision_sha256 = sha256_hex(&bytes);
        Ok(VaultRead {
            document: RawDocument::from_bytes(bytes),
            revision_sha256,
        })
    }

    /// Reads a bounded source prefix without normalizing or writing the note.
    pub fn read_preview(
        &self,
        relative_path: impl AsRef<Path>,
    ) -> Result<VaultReadPreview, VaultError> {
        self.read_preview_with_limit(relative_path, MAX_NOTE_SOURCE_PREVIEW_BYTES)
    }

    /// Reads at most `max_bytes` from a vault file without normalizing or writing it.
    ///
    /// The preview carries a revision only when the complete file fits within the
    /// requested bound. Callers that need to edit a file must reject truncated
    /// previews and use the revision from a complete preview for the write check.
    pub fn read_preview_with_limit(
        &self,
        relative_path: impl AsRef<Path>,
        max_bytes: usize,
    ) -> Result<VaultReadPreview, VaultError> {
        let canonical = self.resolve_vault_path(relative_path.as_ref(), false)?;
        let mut file = fs::File::open(canonical)?;
        let before = file.metadata()?;
        let total_size_bytes = before.len();
        let max_bytes = max_bytes as u64;
        let read_limit = total_size_bytes.min(max_bytes);
        let mut bytes = Vec::with_capacity(read_limit as usize);
        IoRead::by_ref(&mut file)
            .take(read_limit)
            .read_to_end(&mut bytes)?;
        let after = file.metadata()?;
        if bytes.len() as u64 != read_limit
            || before.len() != after.len()
            || before.modified().ok() != after.modified().ok()
        {
            return Err(VaultError::SnapshotChanged);
        }
        let truncated = total_size_bytes > max_bytes;
        let revision_sha256 = (!truncated).then(|| sha256_hex(&bytes));
        Ok(VaultReadPreview {
            source: RawDocument::from_bytes(bytes),
            total_size_bytes,
            truncated,
            revision_sha256,
        })
    }

    /// Capture a sorted, content-addressed view of regular files and symlinks.
    /// Symlink targets are recorded without following them.
    pub fn snapshot(&self) -> Result<VaultSnapshot, VaultError> {
        let mut entries = Vec::new();
        snapshot_directory(&self.canonical_root, &self.canonical_root, &mut entries)?;
        entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        let revision_sha256 = snapshot_revision(&entries);
        Ok(VaultSnapshot {
            entries,
            revision_sha256,
        })
    }

    /// Extract and resolve links from one note against a stable, vault-confined snapshot.
    ///
    /// Regular files, including non-Markdown embeds, participate in file resolution.
    /// Markdown source is read without changing bytes; symlinks are not followed or
    /// treated as candidate targets. A concurrent vault change fails closed.
    pub fn resolve_links_for_note(
        &self,
        relative_path: impl AsRef<Path>,
    ) -> Result<Vec<VaultLinkResolution>, VaultError> {
        let relative_path = normalize_relative_path(relative_path.as_ref())?;
        if !relative_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        {
            return Err(VaultError::NotMarkdownNote(relative_path));
        }

        let before = self.snapshot()?;
        if !before.entries.iter().any(|entry| {
            entry.relative_path == relative_path && entry.kind == VaultSnapshotEntryKind::File
        }) {
            return Err(VaultError::NotAFile(relative_path));
        }

        let relative_path_text = path_to_slashes(&relative_path)?;
        let markdown_sources = self.read_markdown_sources(&before)?;
        let sources: HashMap<String, MarkdownSource> = markdown_sources.into_iter().collect();
        let current_source = sources
            .get(&relative_path_text)
            .ok_or_else(|| VaultError::InvalidMarkdownNote(relative_path.clone()))?;
        let files = before
            .entries
            .iter()
            .filter(|entry| entry.kind == VaultSnapshotEntryKind::File)
            .filter_map(|entry| path_to_slashes(&entry.relative_path).ok())
            .collect::<Vec<_>>();

        let after = self.snapshot()?;
        if before.revision_sha256 != after.revision_sha256 {
            return Err(VaultError::LinkResolutionSnapshotChanged);
        }

        Ok(current_source
            .extract_links()
            .into_iter()
            .map(|reference| {
                let resolution =
                    resolve_link_with_sources(&reference, &files, &relative_path_text, &sources);
                VaultLinkResolution {
                    reference,
                    resolution,
                }
            })
            .collect())
    }

    /// Resolve one Markdown note embed against a stable snapshot, reading only
    /// bounded Markdown sources that can become the rendered target.
    pub fn resolve_note_embed(
        &self,
        current_path: impl AsRef<Path>,
        reference: &LinkReference,
        depth: usize,
        chain: &[String],
    ) -> Result<VaultNoteEmbedResolution, VaultError> {
        self.resolve_note_embed_with_budget(
            current_path.as_ref(),
            reference,
            depth,
            chain,
            &mut InlineImageBudget::single(),
        )
    }

    fn resolve_note_embed_with_budget(
        &self,
        current_path: &Path,
        reference: &LinkReference,
        depth: usize,
        chain: &[String],
        image_budget: &mut InlineImageBudget,
    ) -> Result<VaultNoteEmbedResolution, VaultError> {
        if reference.kind != LinkKind::Embed {
            return Err(VaultError::NotEmbedReference);
        }

        let current_path = normalize_relative_path(current_path)?;
        if !current_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        {
            return Err(VaultError::NotMarkdownNote(current_path));
        }

        let before = self.snapshot()?;
        if !before.entries.iter().any(|entry| {
            entry.relative_path == current_path && entry.kind == VaultSnapshotEntryKind::File
        }) {
            return Err(VaultError::NotAFile(current_path));
        }

        let current_path_text = path_to_slashes(&current_path)?;
        let markdown_entries = before
            .entries
            .iter()
            .filter(|entry| {
                entry.kind == VaultSnapshotEntryKind::File
                    && entry
                        .relative_path
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
            })
            .collect::<Vec<_>>();
        let files = markdown_entries
            .iter()
            .map(|entry| path_to_slashes(&entry.relative_path))
            .collect::<Result<Vec<_>, _>>()?;

        // A present but empty fragment has the same whole-note behavior as no
        // fragment in the renderer's embed path.
        let mut effective_reference = reference.clone();
        if effective_reference
            .subpath
            .as_deref()
            .is_some_and(|subpath| subpath.trim().is_empty())
        {
            effective_reference.subpath = None;
        }

        let path_resolution = resolve_link(&effective_reference, &files, &current_path_text);
        if path_resolution.status == LinkResolutionStatus::Unresolved {
            let all_file_paths = before
                .entries
                .iter()
                .filter(|entry| entry.kind == VaultSnapshotEntryKind::File)
                .filter_map(|entry| {
                    path_to_slashes(&entry.relative_path)
                        .ok()
                        .map(|path| (entry, path))
                })
                .collect::<Vec<_>>();
            let all_files = all_file_paths
                .iter()
                .map(|(_, path)| path.clone())
                .collect::<Vec<_>>();
            let attachment_resolution =
                resolve_link(&effective_reference, &all_files, &current_path_text);
            if attachment_resolution.status != LinkResolutionStatus::Unresolved {
                let image = if attachment_resolution.status == LinkResolutionStatus::Resolved
                    && effective_reference.subpath.is_none()
                {
                    let target = attachment_resolution
                        .target
                        .as_deref()
                        .expect("resolved link has target");
                    let entry = all_file_paths
                        .iter()
                        .find(|(_, path)| path.as_str() == target)
                        .map(|(entry, _)| *entry)
                        .ok_or(VaultError::SnapshotChanged)?;
                    if let Some(format) = inline_image_format(&entry.relative_path) {
                        self.decode_inline_image(entry, format, image_budget)?
                    } else {
                        None
                    }
                } else {
                    None
                };
                let disposition = image
                    .map(VaultNoteEmbedDisposition::Attachment)
                    .unwrap_or(VaultNoteEmbedDisposition::NotRendered);
                return self.finish_note_embed(
                    &before,
                    reference,
                    attachment_resolution,
                    None,
                    disposition,
                );
            }
        }
        let (resolution, slice, disposition) = match path_resolution.status {
            LinkResolutionStatus::External | LinkResolutionStatus::Unresolved => (
                path_resolution,
                None,
                VaultNoteEmbedDisposition::NotRendered,
            ),
            LinkResolutionStatus::Ambiguous if effective_reference.subpath.is_none() => (
                path_resolution,
                None,
                VaultNoteEmbedDisposition::NotRendered,
            ),
            LinkResolutionStatus::Ambiguous => {
                // Depth is independent of the eventual duplicate-basename
                // choice, so reject before inspecting any candidate source.
                if let Some(candidate) = path_resolution.candidates.first()
                    && let Err(TransclusionBlockReason::Depth) =
                        guard_note_transclusion(depth, chain, candidate)
                {
                    return self.finish_note_embed(
                        &before,
                        reference,
                        path_resolution.clone(),
                        None,
                        VaultNoteEmbedDisposition::Blocked(TransclusionBlockReason::Depth),
                    );
                }

                let mut statuses = HashMap::new();
                let mut selected_slice = None;
                let mut selected_path = None;
                for candidate in &path_resolution.candidates {
                    match guard_note_transclusion(depth, chain, candidate) {
                        Err(TransclusionBlockReason::Depth) => {
                            return self.finish_note_embed(
                                &before,
                                reference,
                                path_resolution.clone(),
                                None,
                                VaultNoteEmbedDisposition::Blocked(TransclusionBlockReason::Depth),
                            );
                        }
                        Err(TransclusionBlockReason::Cycle) => {
                            statuses.insert(candidate.clone(), LinkSubpathStatus::Unresolved);
                            continue;
                        }
                        Ok(_) => {}
                    }

                    let Some(entry) = markdown_entries.iter().find(|entry| {
                        path_to_slashes(&entry.relative_path).ok().as_deref()
                            == Some(candidate.as_str())
                    }) else {
                        statuses.insert(candidate.clone(), LinkSubpathStatus::Unresolved);
                        continue;
                    };
                    let bytes = self.read_transclusion_source(entry)?;
                    let Ok(source) = MarkdownSource::parse(bytes) else {
                        statuses.insert(candidate.clone(), LinkSubpathStatus::Unresolved);
                        continue;
                    };
                    let candidate_slice = slice_markdown_subpath(
                        &source,
                        effective_reference.subpath.as_deref().unwrap_or_default(),
                    );
                    statuses.insert(candidate.clone(), candidate_slice.status);
                    if candidate_slice.status == LinkSubpathStatus::Resolved
                        && selected_slice.is_none()
                    {
                        selected_path = Some(candidate.clone());
                        selected_slice = Some(candidate_slice);
                    }
                }

                let resolution = resolve_link_with_subpath_statuses(
                    &effective_reference,
                    &files,
                    &current_path_text,
                    &statuses,
                );
                if resolution.status != LinkResolutionStatus::Resolved
                    || resolution.target.as_deref() != selected_path.as_deref()
                {
                    (resolution, None, VaultNoteEmbedDisposition::NotRendered)
                } else {
                    let target = resolution
                        .target
                        .as_deref()
                        .expect("resolved link has target");
                    match guard_note_transclusion(depth, chain, target) {
                        Ok(guard) => (
                            resolution,
                            selected_slice,
                            VaultNoteEmbedDisposition::Included(guard),
                        ),
                        Err(reason) => {
                            (resolution, None, VaultNoteEmbedDisposition::Blocked(reason))
                        }
                    }
                }
            }
            LinkResolutionStatus::Resolved => {
                let target = path_resolution
                    .target
                    .as_deref()
                    .expect("resolved link has target");
                match guard_note_transclusion(depth, chain, target) {
                    Err(reason) => (
                        path_resolution,
                        None,
                        VaultNoteEmbedDisposition::Blocked(reason),
                    ),
                    Ok(guard) => {
                        let entry = markdown_entries
                            .iter()
                            .find(|entry| {
                                path_to_slashes(&entry.relative_path).ok().as_deref()
                                    == Some(target)
                            })
                            .ok_or(VaultError::SnapshotChanged)?;
                        let bytes = self.read_transclusion_source(entry)?;
                        let source = MarkdownSource::parse(bytes).map_err(|_| {
                            VaultError::InvalidMarkdownNote(entry.relative_path.clone())
                        })?;
                        let selected = slice_markdown_subpath(
                            &source,
                            effective_reference.subpath.as_deref().unwrap_or_default(),
                        );
                        let resolution = if effective_reference.subpath.is_some() {
                            resolve_link_with_subpath_statuses(
                                &effective_reference,
                                &files,
                                &current_path_text,
                                &HashMap::from([(target.to_owned(), selected.status)]),
                            )
                        } else {
                            path_resolution
                        };
                        if resolution.status == LinkResolutionStatus::Resolved
                            && selected.status == LinkSubpathStatus::Resolved
                        {
                            (
                                resolution,
                                Some(selected),
                                VaultNoteEmbedDisposition::Included(guard),
                            )
                        } else {
                            (
                                resolution,
                                Some(selected),
                                VaultNoteEmbedDisposition::NotRendered,
                            )
                        }
                    }
                }
            }
        };

        self.finish_note_embed(&before, reference, resolution, slice, disposition)
    }

    /// Resolve and expand bounded note embeds from one Markdown note.
    ///
    /// Every node must match the same vault snapshot. Expansion stops at the
    /// shared depth/cycle guards or after a bounded number of nodes.
    pub fn resolve_note_embeds_for_note(
        &self,
        current_path: impl AsRef<Path>,
    ) -> Result<VaultNoteEmbedReport, VaultError> {
        let current_path = normalize_relative_path(current_path.as_ref())?;
        if !current_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        {
            return Err(VaultError::NotMarkdownNote(current_path));
        }

        let before = self.snapshot()?;
        let current_entry = before
            .entries
            .iter()
            .find(|entry| {
                entry.relative_path == current_path && entry.kind == VaultSnapshotEntryKind::File
            })
            .ok_or_else(|| VaultError::NotAFile(current_path.clone()))?;
        let current_source = MarkdownSource::parse(self.read_transclusion_source(current_entry)?)
            .map_err(|_| VaultError::InvalidMarkdownNote(current_path.clone()))?;
        let current_path_text = path_to_slashes(&current_path)?;
        let chain = vec![current_path_text];
        let references = current_source
            .extract_links()
            .into_iter()
            .filter(|reference| reference.kind == LinkKind::Embed)
            .collect::<Vec<_>>();

        let mut tree_budget = NoteEmbedTreeBudget {
            expected_snapshot: &before.revision_sha256,
            remaining_nodes: MAX_NOTE_TRANSCLUSION_TREE_NODES,
            image_budget: InlineImageBudget::for_report(),
        };
        let mut embeds = Vec::new();
        let mut truncated = false;
        for reference in references {
            if tree_budget.remaining_nodes == 0 {
                truncated = true;
                break;
            }
            embeds.push(self.resolve_note_embed_tree(
                &current_path,
                &reference,
                0,
                &chain,
                &mut tree_budget,
            )?);
        }

        let after = self.snapshot()?;
        if before.revision_sha256 != after.revision_sha256 {
            return Err(VaultError::LinkResolutionSnapshotChanged);
        }
        Ok(VaultNoteEmbedReport {
            embeds,
            truncated,
            snapshot_sha256: before.revision_sha256,
        })
    }

    fn resolve_note_embed_tree(
        &self,
        current_path: &Path,
        reference: &LinkReference,
        depth: usize,
        chain: &[String],
        tree_budget: &mut NoteEmbedTreeBudget<'_>,
    ) -> Result<VaultNoteEmbedNode, VaultError> {
        debug_assert!(tree_budget.remaining_nodes > 0);
        tree_budget.remaining_nodes -= 1;
        let resolution = self.resolve_note_embed_with_budget(
            current_path,
            reference,
            depth,
            chain,
            &mut tree_budget.image_budget,
        )?;
        if resolution.snapshot_sha256 != tree_budget.expected_snapshot {
            return Err(VaultError::LinkResolutionSnapshotChanged);
        }

        let mut children = Vec::new();
        let mut omitted_children = false;
        if let (VaultNoteEmbedDisposition::Included(guard), Some(slice), Some(target)) = (
            &resolution.disposition,
            &resolution.slice,
            resolution.resolution.target.as_deref(),
        ) && let Some(text) = slice.text.as_deref()
        {
            let source = MarkdownSource::parse(text.as_bytes().to_vec())
                .map_err(|_| VaultError::InvalidMarkdownNote(PathBuf::from(target)))?;
            for child in source
                .extract_links()
                .into_iter()
                .filter(|reference| reference.kind == LinkKind::Embed)
            {
                if tree_budget.remaining_nodes == 0 {
                    omitted_children = true;
                    break;
                }
                children.push(self.resolve_note_embed_tree(
                    Path::new(target),
                    &child,
                    guard.next_depth,
                    &guard.chain,
                    tree_budget,
                )?);
            }
        }

        Ok(VaultNoteEmbedNode {
            resolution,
            children,
            omitted_children,
        })
    }

    fn finish_note_embed(
        &self,
        before: &VaultSnapshot,
        reference: &LinkReference,
        resolution: LinkResolution,
        slice: Option<LinkSubpathSlice>,
        disposition: VaultNoteEmbedDisposition,
    ) -> Result<VaultNoteEmbedResolution, VaultError> {
        let after = self.snapshot()?;
        if before.revision_sha256 != after.revision_sha256 {
            return Err(VaultError::LinkResolutionSnapshotChanged);
        }
        Ok(VaultNoteEmbedResolution {
            reference: reference.clone(),
            resolution,
            slice,
            disposition,
            snapshot_sha256: before.revision_sha256.clone(),
        })
    }

    fn read_transclusion_source(&self, entry: &VaultSnapshotEntry) -> Result<Vec<u8>, VaultError> {
        if entry.size_bytes > MAX_NOTE_TRANSCLUSION_SOURCE_BYTES as u64 {
            return Err(VaultError::TransclusionSourceTooLarge(
                entry.relative_path.clone(),
            ));
        }
        let canonical = self.resolve_vault_path(&entry.relative_path, false)?;
        let mut file = fs::File::open(canonical)?;
        if file.metadata()?.len() != entry.size_bytes {
            return Err(VaultError::SnapshotChanged);
        }
        let mut bytes = Vec::with_capacity(entry.size_bytes as usize);
        IoRead::by_ref(&mut file)
            .take(MAX_NOTE_TRANSCLUSION_SOURCE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_NOTE_TRANSCLUSION_SOURCE_BYTES {
            return Err(VaultError::TransclusionSourceTooLarge(
                entry.relative_path.clone(),
            ));
        }
        if bytes.len() as u64 != entry.size_bytes || sha256_hex(&bytes) != entry.revision_sha256 {
            return Err(VaultError::SnapshotChanged);
        }
        Ok(bytes)
    }

    fn decode_inline_image(
        &self,
        entry: &VaultSnapshotEntry,
        format: ImageFormat,
        budget: &mut InlineImageBudget,
    ) -> Result<Option<VaultInlineImage>, VaultError> {
        if entry.size_bytes > MAX_INLINE_IMAGE_SOURCE_BYTES
            || entry.size_bytes > budget.remaining_source_bytes
            || budget.remaining_images == 0
        {
            return Ok(None);
        }
        budget.remaining_images -= 1;
        budget.remaining_source_bytes -= entry.size_bytes;

        let bytes = self.read_inline_image_source(entry)?;
        let dimensions = catch_unwind(AssertUnwindSafe(|| {
            ImageReader::with_format(Cursor::new(bytes.as_slice()), format).into_dimensions()
        }))
        .ok()
        .and_then(Result::ok);
        let Some((width, height)) = dimensions else {
            return Ok(None);
        };
        if width == 0
            || height == 0
            || width > MAX_INLINE_IMAGE_DIMENSION
            || height > MAX_INLINE_IMAGE_DIMENSION
        {
            return Ok(None);
        }
        let pixel_count = u64::from(width) * u64::from(height);
        if pixel_count > MAX_INLINE_IMAGE_PIXELS || pixel_count > budget.remaining_pixels {
            return Ok(None);
        }
        budget.remaining_pixels -= pixel_count;

        let mut limits = ImageLimits::default();
        limits.max_image_width = Some(MAX_INLINE_IMAGE_DIMENSION);
        limits.max_image_height = Some(MAX_INLINE_IMAGE_DIMENSION);
        limits.max_alloc = Some(MAX_INLINE_IMAGE_DECODER_ALLOCATION);
        let decoded = catch_unwind(AssertUnwindSafe(|| {
            let mut reader = ImageReader::with_format(Cursor::new(bytes.as_slice()), format);
            reader.limits(limits);
            reader.decode()
        }))
        .ok()
        .and_then(Result::ok);
        let Some(decoded) = decoded else {
            return Ok(None);
        };
        let rgba_bytes = catch_unwind(AssertUnwindSafe(|| decoded.into_rgba8().into_raw())).ok();
        let Some(rgba_bytes) = rgba_bytes else {
            return Ok(None);
        };
        let Some(expected_bytes) = pixel_count
            .checked_mul(4)
            .and_then(|length| usize::try_from(length).ok())
        else {
            return Ok(None);
        };
        if rgba_bytes.len() != expected_bytes {
            return Ok(None);
        }

        Ok(Some(VaultInlineImage {
            revision_sha256: entry.revision_sha256.clone(),
            width,
            height,
            rgba_bytes,
        }))
    }

    fn read_inline_image_source(&self, entry: &VaultSnapshotEntry) -> Result<Vec<u8>, VaultError> {
        let canonical = self.resolve_vault_path(&entry.relative_path, false)?;
        let mut file = fs::File::open(canonical)?;
        if file.metadata()?.len() != entry.size_bytes {
            return Err(VaultError::SnapshotChanged);
        }
        let mut bytes = Vec::with_capacity(entry.size_bytes as usize);
        IoRead::by_ref(&mut file)
            .take(MAX_INLINE_IMAGE_SOURCE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 != entry.size_bytes
            || bytes.len() as u64 > MAX_INLINE_IMAGE_SOURCE_BYTES
            || sha256_hex(&bytes) != entry.revision_sha256
        {
            return Err(VaultError::SnapshotChanged);
        }
        Ok(bytes)
    }

    /// Build a read-only rename plan bound to the exact vault snapshot used to
    /// resolve its references. The source tree is sampled again after reading
    /// note contents so concurrent changes fail closed.
    pub fn build_rename_preview(
        &self,
        old_path: impl AsRef<Path>,
        new_path: impl AsRef<Path>,
    ) -> Result<VaultRenamePreview, VaultError> {
        let old_path = normalize_relative_path(old_path.as_ref())?;
        let new_path = normalize_relative_path(new_path.as_ref())?;
        if old_path == new_path {
            return Err(LinkRenamePlanError::SamePath.into());
        }

        let before = self.snapshot()?;
        if !before.entries.iter().any(|entry| {
            entry.relative_path == old_path && entry.kind == VaultSnapshotEntryKind::File
        }) {
            return Err(VaultError::NotAFile(old_path));
        }

        let files = self.read_rename_files(&before)?;
        let after = self.snapshot()?;
        if before.revision_sha256 != after.revision_sha256 {
            return Err(VaultError::SnapshotChanged);
        }

        let old_path_text = path_to_slashes(&old_path)?;
        let new_path_text = path_to_slashes(&new_path)?;
        let plan = build_link_rename_plan(&files, &old_path_text, &new_path_text)?;
        let plan_id =
            rename_preview_identity(&before.revision_sha256, &old_path_text, &new_path_text);
        Ok(VaultRenamePreview {
            plan,
            snapshot_sha256: before.revision_sha256,
            plan_id,
        })
    }

    /// Reject a preview if any vault file, symlink or reference decision changed.
    pub fn verify_rename_preview(&self, preview: &VaultRenamePreview) -> Result<(), VaultError> {
        let current = self.build_rename_preview(&preview.plan.old_path, &preview.plan.new_path)?;
        if current == *preview {
            Ok(())
        } else {
            Err(VaultError::StaleRenamePreview)
        }
    }

    fn read_rename_files(
        &self,
        snapshot: &VaultSnapshot,
    ) -> Result<Vec<RenamePlanFile>, VaultError> {
        Ok(self
            .read_markdown_sources(snapshot)?
            .into_iter()
            .map(|(relative_path, source)| RenamePlanFile {
                relative_path,
                source,
            })
            .collect())
    }

    fn read_markdown_sources(
        &self,
        snapshot: &VaultSnapshot,
    ) -> Result<Vec<(String, MarkdownSource)>, VaultError> {
        let mut sources = Vec::new();
        for entry in &snapshot.entries {
            if entry.kind != VaultSnapshotEntryKind::File
                || !entry
                    .relative_path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
            {
                continue;
            }

            let read = self.read(&entry.relative_path)?;
            if read.revision_sha256 != entry.revision_sha256 {
                return Err(VaultError::SnapshotChanged);
            }
            let Ok(source) = MarkdownSource::parse(read.document.as_bytes().to_vec()) else {
                continue;
            };
            sources.push((path_to_slashes(&entry.relative_path)?, source));
        }
        Ok(sources)
    }

    fn resolve_vault_path(
        &self,
        relative_path: &Path,
        allow_missing_leaf: bool,
    ) -> Result<PathBuf, VaultError> {
        validate_relative_path(relative_path)?;
        let components: Vec<_> = relative_path.components().collect();
        let mut candidate = self.canonical_root.clone();
        for (index, component) in components.iter().enumerate() {
            candidate.push(component.as_os_str());
            let metadata = match fs::symlink_metadata(&candidate) {
                Ok(metadata) => metadata,
                Err(error)
                    if allow_missing_leaf
                        && index + 1 == components.len()
                        && error.kind() == io::ErrorKind::NotFound =>
                {
                    return Ok(candidate);
                }
                Err(error) => return Err(error.into()),
            };
            if metadata.file_type().is_symlink() {
                return Err(VaultError::Symlink(relative_path.to_path_buf()));
            }
            if index + 1 < components.len() && !metadata.is_dir() {
                return Err(VaultError::NotAFile(relative_path.to_path_buf()));
            }
            if index + 1 == components.len() && !metadata.is_file() {
                return Err(VaultError::NotAFile(relative_path.to_path_buf()));
            }
        }
        let canonical = fs::canonicalize(&candidate)?;
        if !canonical.starts_with(&self.canonical_root) {
            return Err(VaultError::OutsideRoot(relative_path.to_path_buf()));
        }
        Ok(canonical)
    }

    pub(crate) fn open_parent_nofollow(
        &self,
        relative_path: &Path,
    ) -> Result<(CapabilityDir, OsString), VaultError> {
        validate_relative_path(relative_path)?;
        let components = relative_path.components().collect::<Vec<_>>();
        let (leaf, parents) = components.split_last().ok_or(VaultError::InvalidPath)?;
        let mut parent = self.capability_root.try_clone()?;
        for component in parents {
            parent = parent.open_dir_nofollow(component.as_os_str())?;
        }
        Ok((parent, leaf.as_os_str().to_os_string()))
    }
}

static NEXT_OPERATION_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) fn create_temporary_name(operation_id: &str) -> OsString {
    // Keep the staging component bounded even when the requested note name is
    // close to the filesystem's per-component limit.
    let mut name = OsString::from(".openobsidian-create-");
    name.push(operation_id);
    name.push(".tmp");
    name
}

#[cfg(unix)]
fn sync_create_directory(directory: &CapabilityDir) -> io::Result<()> {
    directory.open(".")?.sync_all()
}

// Windows does not provide a portable directory-entry flush through the
// standard file API. Creation stays atomic and journal-recoverable for process
// interruption, without claiming power-loss durability for the directory.
#[cfg(not(unix))]
fn sync_create_directory(_directory: &CapabilityDir) -> io::Result<()> {
    Ok(())
}

impl VaultStore {
    /// Open an existing vault and an existing app-owned data directory.
    /// Recovery history and journals are always kept outside the vault.
    pub fn open(
        vault_root: impl AsRef<Path>,
        app_data_root: impl AsRef<Path>,
    ) -> Result<Self, VaultError> {
        let root = VaultRoot::open(vault_root)?;
        let app_data_root = fs::canonicalize(app_data_root)?;
        if !app_data_root.is_dir() || app_data_root.starts_with(&root.canonical_root) {
            return Err(VaultError::InvalidDataDirectory(app_data_root));
        }
        Ok(Self {
            root,
            app_data_root,
            #[cfg(test)]
            fail_before_temp_write: false,
            #[cfg(test)]
            fail_before_replace: false,
            #[cfg(test)]
            fail_committed_journal: false,
            #[cfg(test)]
            fail_rollback_replace: false,
            #[cfg(test)]
            fail_rename_committed_journal: false,
            #[cfg(test)]
            fail_replace_path: None,
            #[cfg(test)]
            external_change_on_failure: None,
            #[cfg(test)]
            create_race_bytes: None,
            #[cfg(test)]
            replace_create_temporary_before_link: None,
            #[cfg(test)]
            fail_create_link: false,
            #[cfg(test)]
            fail_create_write_after_bytes: None,
            #[cfg(test)]
            fail_create_committed_journal: false,
            #[cfg(test)]
            fail_create_temporary_cleanup: false,
        })
    }

    pub fn root(&self) -> &VaultRoot {
        &self.root
    }

    /// Reconcile an editor's base and incoming bytes with the current file.
    ///
    /// Disjoint line edits are written against the revision that was merged.
    /// Overlapping, structural, binary or deleted-file cases preserve incoming
    /// bytes in protected conflict history and leave the vault path untouched.
    /// The final write still checks its revision to detect a concurrent change
    /// that occurs after the merge read.
    pub fn merge_write(
        &self,
        relative_path: impl AsRef<Path>,
        base_bytes: &[u8],
        incoming_bytes: &[u8],
    ) -> Result<VaultMergeWriteResult, VaultError> {
        let relative_path = normalize_relative_path(relative_path.as_ref())?;
        let relative_path_text = path_to_slashes(&relative_path)?;
        let target_path = self.root.resolve_vault_path(&relative_path, true)?;
        let current = self.read_if_present(&relative_path, &target_path)?;
        let base_revision = sha256_hex(base_bytes);
        let incoming_revision = sha256_hex(incoming_bytes);
        let current_revision = current.as_ref().map(|read| read.revision_sha256.clone());
        let merge = match current.as_ref() {
            Some(current) => {
                three_way_merge_bytes(base_bytes, incoming_bytes, current.document.as_bytes())
            }
            None => ThreeWayMergeResult::conflict(base_bytes, incoming_bytes, &[]),
        };

        if merge.status == MergeStatus::Conflict {
            let operation_id = next_operation_id();
            let preserved_incoming_path = self.preserve_bytes(
                "conflicts",
                &operation_id,
                ".incoming",
                &relative_path_text,
                incoming_bytes,
                &incoming_revision,
                Some(&base_revision),
                current_revision.as_deref(),
            )?;
            self.append_journal(
                &operation_id,
                "conflict",
                &relative_path_text,
                Some(&base_revision),
                &incoming_revision,
                None,
            )?;
            return Ok(VaultMergeWriteResult {
                merge,
                written: None,
                preserved_incoming_path: Some(preserved_incoming_path),
            });
        }

        let merged_bytes = merge.bytes.as_deref().ok_or_else(|| {
            VaultError::Journal(io::Error::other(
                "non-conflicting merge result did not contain bytes",
            ))
        })?;
        let merged_revision = sha256_hex(merged_bytes);
        let written = if current_revision.as_deref() == Some(merged_revision.as_str()) {
            None
        } else {
            Some(self.write(VaultWriteRequest {
                relative_path,
                expected_revision_sha256: current_revision,
                bytes: merged_bytes.to_vec(),
            })?)
        };

        Ok(VaultMergeWriteResult {
            merge,
            written,
            preserved_incoming_path: None,
        })
    }

    /// Write a file only when its current SHA-256 revision matches the caller's
    /// expectation. Previous and incoming bytes are stored under app-owned data
    /// before the prepared journal entry; conflicts and failed writes keep their
    /// own preserved versions. Replacement semantics depend on the platform and
    /// filesystem, as documented by `fixtures/sync-atomic-write.json`.
    pub fn write(&self, request: VaultWriteRequest) -> Result<VaultWriteResult, VaultError> {
        let relative_path = normalize_relative_path(&request.relative_path)?;
        let relative_path_text = path_to_slashes(&relative_path)?;
        let target_path = self.root.resolve_vault_path(&relative_path, true)?;
        let operation_id = next_operation_id();
        let before = self.read_if_present(&relative_path, &target_path)?;
        let current_revision = before.as_ref().map(|read| read.revision_sha256.clone());
        if current_revision.as_deref() != request.expected_revision_sha256.as_deref() {
            let preserved_path = self.preserve_bytes(
                "conflicts",
                &operation_id,
                ".incoming",
                &relative_path_text,
                &request.bytes,
                &sha256_hex(&request.bytes),
                request.expected_revision_sha256.as_deref(),
                current_revision.as_deref(),
            )?;
            self.append_journal(
                &operation_id,
                "conflict",
                &relative_path_text,
                request.expected_revision_sha256.as_deref(),
                &sha256_hex(&request.bytes),
                None,
            )?;
            return Err(VaultError::RevisionConflict {
                relative_path,
                expected_revision: request.expected_revision_sha256,
                current_revision,
                preserved_path,
            });
        }

        let next_revision = sha256_hex(&request.bytes);
        if let Some(previous) = &before
            && let Err(error) = self.preserve_bytes(
                "recovery",
                &format!("{operation_id}-previous"),
                ".bin",
                &relative_path_text,
                previous.document.as_bytes(),
                &previous.revision_sha256,
                request.expected_revision_sha256.as_deref(),
                current_revision.as_deref(),
            )
        {
            let _ = self.append_journal(
                &operation_id,
                "failed",
                &relative_path_text,
                request.expected_revision_sha256.as_deref(),
                &next_revision,
                Some(&error.to_string()),
            );
            return Err(error);
        }

        if let Err(error) = self.preserve_bytes(
            "recovery",
            &format!("{operation_id}-incoming"),
            ".bin",
            &relative_path_text,
            &request.bytes,
            &next_revision,
            request.expected_revision_sha256.as_deref(),
            current_revision.as_deref(),
        ) {
            let _ = self.append_journal(
                &operation_id,
                "failed",
                &relative_path_text,
                request.expected_revision_sha256.as_deref(),
                &next_revision,
                Some(&error.to_string()),
            );
            return Err(error);
        }

        self.append_journal(
            &operation_id,
            "prepared",
            &relative_path_text,
            request.expected_revision_sha256.as_deref(),
            &next_revision,
            None,
        )?;

        let latest_revision = match self.read_if_present(&relative_path, &target_path) {
            Ok(read) => read.map(|read| read.revision_sha256),
            Err(error) => {
                let _ = self.preserve_bytes(
                    "failed",
                    &operation_id,
                    ".bin",
                    &relative_path_text,
                    &request.bytes,
                    &next_revision,
                    request.expected_revision_sha256.as_deref(),
                    current_revision.as_deref(),
                );
                let _ = self.append_journal(
                    &operation_id,
                    "failed",
                    &relative_path_text,
                    request.expected_revision_sha256.as_deref(),
                    &next_revision,
                    Some(&error.to_string()),
                );
                return Err(error);
            }
        };
        if latest_revision.as_deref() != current_revision.as_deref() {
            let preserved_path = self.preserve_bytes(
                "conflicts",
                &format!("{operation_id}-late-conflict"),
                ".incoming",
                &relative_path_text,
                &request.bytes,
                &next_revision,
                request.expected_revision_sha256.as_deref(),
                latest_revision.as_deref(),
            )?;
            let message = "vault file changed after the write was prepared";
            let _ = self.append_journal(
                &operation_id,
                "failed",
                &relative_path_text,
                request.expected_revision_sha256.as_deref(),
                &next_revision,
                Some(message),
            );
            return Err(VaultError::RevisionConflict {
                relative_path,
                expected_revision: request.expected_revision_sha256,
                current_revision: latest_revision,
                preserved_path,
            });
        }

        if let Err(error) =
            self.atomic_replace(&target_path, &relative_path, &operation_id, &request.bytes)
        {
            let preservation = self.preserve_bytes(
                "failed",
                &operation_id,
                ".bin",
                &relative_path_text,
                &request.bytes,
                &next_revision,
                request.expected_revision_sha256.as_deref(),
                current_revision.as_deref(),
            );
            #[cfg(windows)]
            let target_was_lost = request.expected_revision_sha256.is_some()
                && matches!(self.read_if_present(&relative_path, &target_path), Ok(None));
            #[cfg(not(windows))]
            let target_was_lost = false;
            if target_was_lost {
                let preservation_note = preservation
                    .as_ref()
                    .err()
                    .map(|error| format!("; failed-write preservation also failed: {error}"))
                    .unwrap_or_default();
                let reason = format!(
                    "atomic replacement failed: {error}; the previous target is missing and requires startup recovery{preservation_note}"
                );
                let _ = self.append_journal(
                    &operation_id,
                    "recovery_required",
                    &relative_path_text,
                    request.expected_revision_sha256.as_deref(),
                    &next_revision,
                    Some(&reason),
                );
                return Err(VaultError::RecoveryRequired {
                    relative_path,
                    reason,
                });
            }
            let _ = self.append_journal(
                &operation_id,
                "failed",
                &relative_path_text,
                request.expected_revision_sha256.as_deref(),
                &next_revision,
                Some(&error.to_string()),
            );
            if let Err(preservation_error) = preservation {
                return Err(VaultError::RecoveryRequired {
                    relative_path,
                    reason: format!(
                        "write failed: {error}; preserving incoming bytes failed: {preservation_error}"
                    ),
                });
            }
            return Err(error);
        }

        if let Err(journal_error) = self.append_journal(
            &operation_id,
            "committed",
            &relative_path_text,
            request.expected_revision_sha256.as_deref(),
            &next_revision,
            None,
        ) {
            let rollback = self.rollback_single_write(
                &target_path,
                &relative_path,
                &operation_id,
                before.as_ref(),
                &next_revision,
            );
            match rollback {
                Ok(()) => {
                    let _ = self.append_journal(
                        &operation_id,
                        "failed",
                        &relative_path_text,
                        request.expected_revision_sha256.as_deref(),
                        &next_revision,
                        Some(&journal_error.to_string()),
                    );
                }
                Err(rollback_error) => {
                    let reason = format!(
                        "journal commit failed: {journal_error}; rollback failed: {rollback_error}"
                    );
                    let _ = self.append_journal(
                        &operation_id,
                        "recovery_required",
                        &relative_path_text,
                        request.expected_revision_sha256.as_deref(),
                        &next_revision,
                        Some(&reason),
                    );
                    return Err(VaultError::RecoveryRequired {
                        relative_path,
                        reason,
                    });
                }
            }
            return Err(journal_error);
        }

        Ok(VaultWriteResult {
            read: VaultRead {
                document: RawDocument::from_bytes(request.bytes),
                revision_sha256: next_revision,
            },
            operation_id,
        })
    }

    /// Creates a new vault file without replacing an existing or racing entry.
    /// Incoming bytes are preserved in app-owned recovery history before the
    /// prepared journal record. Publication uses a hard link from a complete,
    /// same-directory temporary file so readers never observe a partial target.
    pub fn create_new(&self, request: VaultCreateRequest) -> Result<VaultCreateResult, VaultError> {
        let relative_path = normalize_relative_path(&request.relative_path)?;
        let relative_path_text = path_to_slashes(&relative_path)?;
        // Keep the checked parent directory open through publication. Every
        // parent component is opened without following symlinks, and all
        // namespace operations below use this directory capability.
        let (parent, target_name) = self.root.open_parent_nofollow(&relative_path)?;
        let operation_id = next_operation_id();
        let next_revision = sha256_hex(&request.bytes);

        let before = self.read_create_target_at(&parent, &target_name, &relative_path)?;
        if let Some(current) = before {
            return self.create_destination_conflict(
                &operation_id,
                relative_path,
                &relative_path_text,
                &request.bytes,
                &next_revision,
                Some(&current.revision_sha256),
            );
        }

        if let Err(error) = self.preserve_bytes(
            "recovery",
            &format!("{operation_id}-incoming"),
            ".bin",
            &relative_path_text,
            &request.bytes,
            &next_revision,
            None,
            None,
        ) {
            let _ = self.append_create_journal(
                &operation_id,
                "failed",
                &relative_path_text,
                None,
                &next_revision,
                Some(&error.to_string()),
            );
            return Err(error);
        }

        self.append_create_journal(
            &operation_id,
            "prepared",
            &relative_path_text,
            None,
            &next_revision,
            None,
        )?;

        match self.read_create_target_at(&parent, &target_name, &relative_path) {
            Ok(Some(current)) => {
                return self.create_destination_conflict(
                    &operation_id,
                    relative_path,
                    &relative_path_text,
                    &request.bytes,
                    &next_revision,
                    Some(&current.revision_sha256),
                );
            }
            Ok(None) => {}
            Err(error) => {
                let reason = error.to_string();
                let _ = self.append_create_journal(
                    &operation_id,
                    "recovery_required",
                    &relative_path_text,
                    None,
                    &next_revision,
                    Some(&reason),
                );
                return Err(error);
            }
        }

        let (temporary_name, temporary_identity) = match self.atomic_create_only(
            &parent,
            &target_name,
            &relative_path,
            &operation_id,
            &request.bytes,
            &next_revision,
        ) {
            Ok(staging) => staging,
            Err(error) => {
                if let VaultError::RecoveryRequired { reason, .. } = &error {
                    let reason = reason.clone();
                    let _ = self.append_create_journal(
                        &operation_id,
                        "recovery_required",
                        &relative_path_text,
                        None,
                        &next_revision,
                        Some(&reason),
                    );
                    return Err(error);
                }
                match self.read_create_target_at(&parent, &target_name, &relative_path) {
                    Ok(Some(current)) => {
                        return self.create_destination_conflict(
                            &operation_id,
                            relative_path,
                            &relative_path_text,
                            &request.bytes,
                            &next_revision,
                            Some(&current.revision_sha256),
                        );
                    }
                    Ok(None) => {
                        let _ = self.append_create_journal(
                            &operation_id,
                            "failed",
                            &relative_path_text,
                            None,
                            &next_revision,
                            Some(&error.to_string()),
                        );
                        return Err(error);
                    }
                    Err(path_error) => {
                        let reason =
                            format!("create failed: {error}; target check failed: {path_error}");
                        let _ = self.append_create_journal(
                            &operation_id,
                            "recovery_required",
                            &relative_path_text,
                            None,
                            &next_revision,
                            Some(&reason),
                        );
                        return Err(VaultError::RecoveryRequired {
                            relative_path,
                            reason,
                        });
                    }
                }
            }
        };

        let published = self.read_create_target_at(&parent, &target_name, &relative_path)?;
        let stage_matches = self.create_entry_matches_handle_at(
            &parent,
            &temporary_name,
            &relative_path,
            &temporary_identity,
        )?;
        let target_matches = self.create_entry_matches_handle_at(
            &parent,
            &target_name,
            &relative_path,
            &temporary_identity,
        )?;
        if published
            .as_ref()
            .is_none_or(|read| read.revision_sha256 != next_revision)
            || !stage_matches
            || !target_matches
        {
            let reason =
                "published create target does not match the operation's staged file".to_owned();
            let _ = self.append_create_journal(
                &operation_id,
                "recovery_required",
                &relative_path_text,
                None,
                &next_revision,
                Some(&reason),
            );
            return Err(VaultError::RecoveryRequired {
                relative_path,
                reason,
            });
        }

        if let Err(error) = sync_create_directory(&parent) {
            let reason = format!("published create directory could not be synced: {error}");
            let _ = self.append_create_journal(
                &operation_id,
                "recovery_required",
                &relative_path_text,
                None,
                &next_revision,
                Some(&reason),
            );
            return Err(VaultError::RecoveryRequired {
                relative_path,
                reason,
            });
        }

        let published_after_sync =
            self.read_create_target_at(&parent, &target_name, &relative_path)?;
        let stage_matches_after_sync = self.create_entry_matches_handle_at(
            &parent,
            &temporary_name,
            &relative_path,
            &temporary_identity,
        )?;
        let target_matches_after_sync = self.create_entry_matches_handle_at(
            &parent,
            &target_name,
            &relative_path,
            &temporary_identity,
        )?;
        if published_after_sync
            .as_ref()
            .is_none_or(|read| read.revision_sha256 != next_revision)
            || !stage_matches_after_sync
            || !target_matches_after_sync
        {
            let reason = "create publication changed before its commit record".to_owned();
            let _ = self.append_create_journal(
                &operation_id,
                "recovery_required",
                &relative_path_text,
                None,
                &next_revision,
                Some(&reason),
            );
            return Err(VaultError::RecoveryRequired {
                relative_path,
                reason,
            });
        }

        if let Err(journal_error) = self.append_create_journal(
            &operation_id,
            "committed",
            &relative_path_text,
            None,
            &next_revision,
            None,
        ) {
            let reason =
                format!("file was published but its commit journal failed: {journal_error}");
            let _ = self.append_create_journal(
                &operation_id,
                "recovery_required",
                &relative_path_text,
                None,
                &next_revision,
                Some(&reason),
            );
            return Err(VaultError::RecoveryRequired {
                relative_path,
                reason,
            });
        }

        // The committed record is durable before removing the second hard link.
        // Recovery can identify and clean a leftover link if the process stops here.
        let _ = self.remove_valid_create_temporary_at(CreateTemporaryCleanup {
            parent: &parent,
            temporary_name: &temporary_name,
            target_name: &target_name,
            relative_path: &relative_path,
            expected_revision: &next_revision,
            require_target_link: true,
            expected_file: Some(&temporary_identity),
        });
        let _ = sync_create_directory(&parent);

        Ok(VaultCreateResult {
            read: VaultRead {
                document: RawDocument::from_bytes(request.bytes),
                revision_sha256: next_revision,
            },
            operation_id,
        })
    }

    pub(crate) fn read_create_target_at(
        &self,
        parent: &CapabilityDir,
        target_name: &OsStr,
        relative_path: &Path,
    ) -> Result<Option<VaultRead>, VaultError> {
        let Some(mut file) = self.open_create_file_at(parent, target_name, relative_path)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let revision_sha256 = sha256_hex(&bytes);
        Ok(Some(VaultRead {
            document: RawDocument::from_bytes(bytes),
            revision_sha256,
        }))
    }

    fn open_create_file_at(
        &self,
        parent: &CapabilityDir,
        name: &OsStr,
        relative_path: &Path,
    ) -> Result<Option<CapabilityFile>, VaultError> {
        let metadata = match parent.symlink_metadata(name) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            return Err(VaultError::Symlink(relative_path.to_path_buf()));
        }
        if !metadata.is_file() {
            return Err(VaultError::NotAFile(relative_path.to_path_buf()));
        }
        let mut options = CapabilityOpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        parent
            .open_with(name, &options)
            .map(Some)
            .map_err(VaultError::from)
    }

    pub(crate) fn create_entries_same_file_at(
        &self,
        parent: &CapabilityDir,
        first_name: &OsStr,
        second_name: &OsStr,
        relative_path: &Path,
    ) -> Result<bool, VaultError> {
        let Some(first) = self.open_create_file_at(parent, first_name, relative_path)? else {
            return Ok(false);
        };
        let Some(second) = self.open_create_file_at(parent, second_name, relative_path)? else {
            return Ok(false);
        };
        let first = SameFileHandle::from_file(first.into_std())?;
        let second = SameFileHandle::from_file(second.into_std())?;
        Ok(first == second)
    }

    pub(crate) fn prepare_create_temporary_at(
        &self,
        parent: &CapabilityDir,
        operation_id: &str,
        bytes: &[u8],
        expected_revision: &str,
    ) -> Result<(OsString, SameFileHandle), String> {
        let temporary_name = create_temporary_name(operation_id);
        if sha256_hex(bytes) != expected_revision {
            return Err("incoming create bytes do not match the journaled revision".to_owned());
        }
        match parent.symlink_metadata(&temporary_name) {
            Ok(_) => {
                return Err(
                    "existing create staging entry has no retained operation identity and is preserved for explicit recovery".to_owned(),
                );
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("create staging entry cannot be checked: {error}"));
            }
        }

        let mut options = CapabilityOpenOptions::new();
        options.write(true).create_new(true);
        let mut file = parent
            .open_with(&temporary_name, &options)
            .map_err(|error| format!("create staging file cannot be created: {error}"))?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("create staging file cannot be written: {error}"))?;
        let identity = SameFileHandle::from_file(
            file.try_clone()
                .map_err(|error| format!("create staging identity cannot be retained: {error}"))?
                .into_std(),
        )
        .map_err(|error| format!("create staging identity cannot be retained: {error}"))?;
        Ok((temporary_name, identity))
    }

    pub(crate) fn create_entry_matches_handle_at(
        &self,
        parent: &CapabilityDir,
        name: &OsStr,
        relative_path: &Path,
        expected: &SameFileHandle,
    ) -> Result<bool, VaultError> {
        let Some(file) = self.open_create_file_at(parent, name, relative_path)? else {
            return Ok(false);
        };
        let actual = SameFileHandle::from_file(file.into_std())?;
        Ok(&actual == expected)
    }

    pub(crate) fn open_create_entry_identity_at(
        &self,
        parent: &CapabilityDir,
        name: &OsStr,
        relative_path: &Path,
    ) -> Result<Option<SameFileHandle>, VaultError> {
        self.open_create_file_at(parent, name, relative_path)?
            .map(|file| SameFileHandle::from_file(file.into_std()).map_err(VaultError::from))
            .transpose()
    }

    pub(crate) fn remove_valid_create_temporary_at(
        &self,
        cleanup: CreateTemporaryCleanup<'_>,
    ) -> Result<(), String> {
        let CreateTemporaryCleanup {
            parent,
            temporary_name,
            target_name,
            relative_path,
            expected_revision,
            require_target_link,
            expected_file,
        } = cleanup;
        match self.read_create_target_at(parent, temporary_name, relative_path) {
            Ok(None) => Ok(()),
            Ok(Some(staged)) => {
                if let Some(expected_file) = expected_file {
                    if !self
                        .create_entry_matches_handle_at(
                            parent,
                            temporary_name,
                            relative_path,
                            expected_file,
                        )
                        .map_err(|error| {
                            format!("create staging identity cannot be checked: {error}")
                        })?
                    {
                        return Err(
                            "create staging entry is not owned by this operation".to_owned()
                        );
                    }
                    if !require_target_link && staged.revision_sha256 != expected_revision {
                        return Err(
                            "create staging file no longer matches the operation's revision"
                                .to_owned(),
                        );
                    }
                }
                if require_target_link {
                    let target = self
                        .read_create_target_at(parent, target_name, relative_path)
                        .map_err(|error| {
                            format!("published create target cannot be checked: {error}")
                        })?;
                    if !matches!(target.as_ref(), Some(target) if target.revision_sha256 == staged.revision_sha256)
                    {
                        return Err("published create target and staging bytes differ".to_owned());
                    }
                    if !self
                        .create_entries_same_file_at(
                            parent,
                            temporary_name,
                            target_name,
                            relative_path,
                        )
                        .map_err(|error| {
                            format!("create staging identity cannot be checked: {error}")
                        })?
                    {
                        return Err(
                            "create staging entry is not the published target's file".to_owned()
                        );
                    }
                } else if expected_file.is_none() {
                    return Err(
                        "create staging entry ownership cannot be verified after interruption"
                            .to_owned(),
                    );
                }
                #[cfg(test)]
                if self.fail_create_temporary_cleanup {
                    return Err("injected create staging cleanup failure".to_owned());
                }
                parent
                    .remove_file(temporary_name)
                    .map_err(|error| format!("create staging file cannot be removed: {error}"))
            }
            Err(error) => Err(format!("create staging file cannot be checked: {error}")),
        }
    }

    fn remove_failed_create_temporary_at(
        &self,
        parent: &CapabilityDir,
        temporary_name: &OsStr,
        relative_path: &Path,
        bytes: &[u8],
        expected_file: &SameFileHandle,
    ) -> Result<(), String> {
        match self.read_create_target_at(parent, temporary_name, relative_path) {
            Ok(None) => Ok(()),
            Ok(Some(read)) => {
                if !bytes.starts_with(read.document.as_bytes())
                    || !self
                        .create_entry_matches_handle_at(
                            parent,
                            temporary_name,
                            relative_path,
                            expected_file,
                        )
                        .map_err(|error| {
                            format!("failed create staging identity cannot be checked: {error}")
                        })?
                {
                    return Err("failed create staging entry is not owned by this operation".into());
                }
                parent.remove_file(temporary_name).map_err(|error| {
                    format!("failed create staging file cannot be removed: {error}")
                })
            }
            Err(error) => Err(format!(
                "failed create staging file cannot be checked: {error}"
            )),
        }
    }

    fn create_destination_conflict(
        &self,
        operation_id: &str,
        relative_path: PathBuf,
        relative_path_text: &str,
        incoming_bytes: &[u8],
        incoming_revision: &str,
        current_revision: Option<&str>,
    ) -> Result<VaultCreateResult, VaultError> {
        let preserved_path = self.preserve_bytes(
            "conflicts",
            &format!("{operation_id}-incoming"),
            ".incoming",
            relative_path_text,
            incoming_bytes,
            incoming_revision,
            None,
            current_revision,
        )?;
        self.append_create_journal(
            operation_id,
            "conflict",
            relative_path_text,
            None,
            incoming_revision,
            Some("create destination already exists"),
        )?;
        Err(VaultError::CreateDestinationExists {
            relative_path,
            preserved_path,
        })
    }

    /// Apply revision-bound writes in order and journal their batch outcome.
    ///
    /// The vault filesystem does not provide a multi-file atomic replacement:
    /// writes completed before a later failure remain committed. Each write
    /// keeps its own recovery history and journal entries, while the batch
    /// record identifies the complete path set and final outcome.
    pub fn write_batch(
        &self,
        mut requests: Vec<VaultWriteRequest>,
    ) -> Result<Vec<VaultWriteResult>, VaultError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let operation_id = next_operation_id();
        let paths = requests
            .iter_mut()
            .map(|request| {
                let relative_path = normalize_relative_path(&request.relative_path)?;
                let relative_path_text = path_to_slashes(&relative_path)?;
                request.relative_path = relative_path;
                Ok(relative_path_text)
            })
            .collect::<Result<Vec<_>, VaultError>>()?;
        self.append_batch_journal(&operation_id, "prepared", &paths, None)?;

        let outcome = (|| -> Result<Vec<VaultWriteResult>, VaultError> {
            for (index, request) in requests.iter().enumerate() {
                let target_path = self.root.resolve_vault_path(&request.relative_path, true)?;
                let current = self.read_if_present(&request.relative_path, &target_path)?;
                let current_revision = current.as_ref().map(|read| read.revision_sha256.clone());
                if current_revision.as_deref() != request.expected_revision_sha256.as_deref() {
                    let next_revision = sha256_hex(&request.bytes);
                    let preserved_path = self.preserve_bytes(
                        "conflicts",
                        &format!("{operation_id}-conflict-{index}"),
                        ".incoming",
                        &paths[index],
                        &request.bytes,
                        &next_revision,
                        request.expected_revision_sha256.as_deref(),
                        current_revision.as_deref(),
                    )?;
                    return Err(VaultError::RevisionConflict {
                        relative_path: request.relative_path.clone(),
                        expected_revision: request.expected_revision_sha256.clone(),
                        current_revision,
                        preserved_path,
                    });
                }
            }

            requests
                .into_iter()
                .map(|request| self.write(request))
                .collect()
        })();

        match outcome {
            Ok(results) => {
                self.append_batch_journal(&operation_id, "committed", &paths, None)?;
                Ok(results)
            }
            Err(error) => {
                self.append_batch_journal(
                    &operation_id,
                    "failed",
                    &paths,
                    Some(&error.to_string()),
                )?;
                Err(error)
            }
        }
    }

    fn read_if_present(
        &self,
        relative_path: &Path,
        target_path: &Path,
    ) -> Result<Option<VaultRead>, VaultError> {
        match fs::symlink_metadata(target_path) {
            Ok(_) => self.root.read(relative_path).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn atomic_replace(
        &self,
        target_path: &Path,
        relative_path: &Path,
        operation_id: &str,
        bytes: &[u8],
    ) -> Result<(), VaultError> {
        let parent = target_path.parent().ok_or(VaultError::InvalidPath)?;
        let file_name = target_path
            .file_name()
            .ok_or(VaultError::InvalidPath)?
            .to_string_lossy();
        let temporary_path = parent.join(format!(".{file_name}.{operation_id}.tmp"));
        let result = (|| -> io::Result<()> {
            #[cfg(test)]
            if self.fail_before_temp_write {
                return Err(io::Error::other(
                    "injected disk-full fault before the target temporary write",
                ));
            }
            let mut temporary = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary_path)?;
            temporary.write_all(bytes)?;
            temporary.sync_all()?;
            drop(temporary);
            #[cfg(test)]
            let injected_error = if self.fail_before_replace {
                Some("injected permission loss before target replacement")
            } else if self.fail_replace_path.as_deref() == Some(relative_path)
                || (self.fail_rollback_replace && operation_id.ends_with("-rollback"))
            {
                Some("injected atomic replace failure")
            } else {
                None
            };
            #[cfg(test)]
            if let Some(message) = injected_error {
                if let Some((external_path, external_bytes)) = &self.external_change_on_failure {
                    let external_path = self
                        .root
                        .resolve_vault_path(external_path, false)
                        .map_err(|error| io::Error::other(error.to_string()))?;
                    fs::write(external_path, external_bytes)?;
                }
                return Err(io::Error::other(message));
            }
            replace_temporary(&temporary_path, target_path, operation_id)
        })();

        if temporary_path.exists() {
            let _ = fs::remove_file(&temporary_path);
        }
        result.map_err(|source| VaultError::WriteFailed {
            relative_path: relative_path.to_path_buf(),
            source,
        })
    }

    fn atomic_create_only(
        &self,
        parent: &CapabilityDir,
        target_name: &OsStr,
        relative_path: &Path,
        operation_id: &str,
        bytes: &[u8],
        expected_revision: &str,
    ) -> Result<(OsString, SameFileHandle), VaultError> {
        let temporary_name = create_temporary_name(operation_id);
        let mut owns_temporary = false;
        let mut owned_identity = None;
        let publish_result = (|| -> io::Result<()> {
            let mut options = CapabilityOpenOptions::new();
            options.write(true).create_new(true);
            let mut temporary = parent.open_with(&temporary_name, &options)?;
            owns_temporary = true;
            owned_identity = Some(SameFileHandle::from_file(
                temporary.try_clone()?.into_std(),
            )?);
            #[cfg(test)]
            if let Some(prefix_length) = self.fail_create_write_after_bytes {
                temporary.write_all(&bytes[..prefix_length.min(bytes.len())])?;
                return Err(io::Error::other("injected create staging write failure"));
            }
            let write_result = temporary
                .write_all(bytes)
                .and_then(|()| temporary.sync_all());
            drop(temporary);
            write_result?;

            #[cfg(test)]
            if let Some(replacement_bytes) = self.replace_create_temporary_before_link.as_deref() {
                parent.remove_file(&temporary_name)?;
                let mut options = CapabilityOpenOptions::new();
                options.write(true).create_new(true);
                let mut replacement = parent.open_with(&temporary_name, &options)?;
                replacement.write_all(replacement_bytes)?;
                replacement.sync_all()?;
                drop(replacement);
            }

            let staged = self
                .read_create_target_at(parent, &temporary_name, relative_path)
                .map_err(|error| io::Error::other(error.to_string()))?
                .ok_or_else(|| io::Error::other("create staging file disappeared"))?;
            if staged.revision_sha256 != expected_revision {
                return Err(io::Error::other(
                    "create staging file changed before publication",
                ));
            }
            if !self
                .create_entry_matches_handle_at(
                    parent,
                    &temporary_name,
                    relative_path,
                    owned_identity.as_ref().ok_or_else(|| {
                        io::Error::other("create staging identity is unavailable")
                    })?,
                )
                .map_err(|error| io::Error::other(error.to_string()))?
            {
                return Err(io::Error::other(
                    "create staging entry changed before publication",
                ));
            }

            #[cfg(test)]
            if let Some(race_bytes) = self.create_race_bytes.as_deref() {
                let mut options = CapabilityOpenOptions::new();
                options.write(true).create_new(true);
                let mut raced_target = parent.open_with(target_name, &options)?;
                let race_result = raced_target
                    .write_all(race_bytes)
                    .and_then(|()| raced_target.sync_all());
                drop(raced_target);
                if let Err(error) = race_result {
                    let _ = parent.remove_file(target_name);
                    return Err(error);
                }
            }

            #[cfg(test)]
            if self.fail_create_link {
                return Err(io::Error::other(
                    "injected create-only hard-link publication failure",
                ));
            }

            parent.hard_link(&temporary_name, parent, target_name)
        })();
        match publish_result {
            Ok(()) => owned_identity
                .map(|identity| (temporary_name, identity))
                .ok_or_else(|| VaultError::RecoveryRequired {
                    relative_path: relative_path.to_path_buf(),
                    reason: "create publication completed without a retained staging identity"
                        .to_owned(),
                }),
            Err(source) if !owns_temporary => Err(VaultError::WriteFailed {
                relative_path: relative_path.to_path_buf(),
                source,
            }),
            Err(source) => match owned_identity
                .as_ref()
                .ok_or_else(|| "failed create staging identity could not be retained".to_owned())
                .and_then(|identity| {
                    self.remove_failed_create_temporary_at(
                        parent,
                        &temporary_name,
                        relative_path,
                        bytes,
                        identity,
                    )
                }) {
                Ok(()) => Err(VaultError::WriteFailed {
                    relative_path: relative_path.to_path_buf(),
                    source,
                }),
                Err(cleanup_error) => Err(VaultError::RecoveryRequired {
                    relative_path: relative_path.to_path_buf(),
                    reason: format!(
                        "create publication failed: {source}; staging cleanup also failed: {cleanup_error}"
                    ),
                }),
            },
        }
    }

    fn rollback_single_write(
        &self,
        target_path: &Path,
        relative_path: &Path,
        operation_id: &str,
        before: Option<&VaultRead>,
        next_revision: &str,
    ) -> Result<(), String> {
        let current = match self.root.read(relative_path) {
            Ok(current) => Some(current),
            Err(VaultError::Root(error)) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.to_string()),
        };
        if current.as_ref().map(|read| read.revision_sha256.as_str()) != Some(next_revision) {
            if current.is_none() && before.is_none() {
                return Ok(());
            }
            return Err("file changed after the write; rollback left it untouched".to_owned());
        }
        match before {
            Some(previous) => self
                .atomic_replace(
                    target_path,
                    relative_path,
                    &format!("{operation_id}-rollback"),
                    previous.document.as_bytes(),
                )
                .map_err(|error| error.to_string()),
            None => fs::remove_file(target_path).map_err(|error| error.to_string()),
        }
    }

    fn append_journal(
        &self,
        operation_id: &str,
        state: &str,
        relative_path: &str,
        expected_revision: Option<&str>,
        next_revision: &str,
        error: Option<&str>,
    ) -> Result<(), VaultError> {
        #[cfg(test)]
        if state == "committed" && self.fail_committed_journal {
            return Err(VaultError::Journal(io::Error::other(
                "injected committed journal failure",
            )));
        }
        let error_json = error.map_or_else(|| "null".to_owned(), json_string);
        let line = format!(
            "{{\"id\":{},\"operation\":\"write\",\"state\":{},\"relative_path\":{},\"expected_revision\":{},\"next_revision\":{},\"recorded_at\":{},\"error\":{}}}\n",
            json_string(operation_id),
            json_string(state),
            json_string(relative_path),
            json_option_string(expected_revision),
            json_string(next_revision),
            json_string(&timestamp()),
            error_json,
        );
        self.append_journal_line(&line)
    }

    fn append_create_journal(
        &self,
        operation_id: &str,
        state: &str,
        relative_path: &str,
        expected_revision: Option<&str>,
        next_revision: &str,
        error: Option<&str>,
    ) -> Result<(), VaultError> {
        #[cfg(test)]
        if state == "committed" && self.fail_create_committed_journal {
            return Err(VaultError::Journal(io::Error::other(
                "injected create commit journal failure",
            )));
        }
        let error_json = error.map_or_else(|| "null".to_owned(), json_string);
        let line = format!(
            "{{\"id\":{},\"operation\":\"create\",\"state\":{},\"relative_path\":{},\"expected_revision\":{},\"next_revision\":{},\"recorded_at\":{},\"error\":{}}}\n",
            json_string(operation_id),
            json_string(state),
            json_string(relative_path),
            json_option_string(expected_revision),
            json_string(next_revision),
            json_string(&timestamp()),
            error_json,
        );
        self.append_journal_line(&line)
    }

    fn append_batch_journal(
        &self,
        operation_id: &str,
        state: &str,
        paths: &[String],
        error: Option<&str>,
    ) -> Result<(), VaultError> {
        let paths_json = paths
            .iter()
            .map(|path| json_string(path))
            .collect::<Vec<_>>()
            .join(",");
        let error_json = error.map_or_else(|| "null".to_owned(), json_string);
        let line = format!(
            "{{\"id\":{},\"operation\":\"batch\",\"state\":{},\"paths\":[{}],\"recorded_at\":{},\"error\":{}}}\n",
            json_string(operation_id),
            json_string(state),
            paths_json,
            json_string(&timestamp()),
            error_json,
        );
        self.append_journal_line(&line)
    }

    fn append_journal_line(&self, line: &str) -> Result<(), VaultError> {
        let journal_path = self.app_data_root.join("journal.jsonl");
        match fs::symlink_metadata(&journal_path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(VaultError::InvalidDataDirectory(journal_path));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut journal = OpenOptions::new()
            .create(true)
            .append(true)
            .open(journal_path)
            .map_err(VaultError::Journal)?;
        journal
            .write_all(line.as_bytes())
            .map_err(VaultError::Journal)?;
        journal.sync_all().map_err(VaultError::Journal)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn preserve_bytes(
        &self,
        category: &str,
        record_id: &str,
        extension: &str,
        relative_path: &str,
        bytes: &[u8],
        revision: &str,
        expected_revision: Option<&str>,
        current_revision: Option<&str>,
    ) -> Result<PathBuf, VaultError> {
        let directory = self.app_data_root.join(category);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(VaultError::InvalidDataDirectory(directory));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir(&directory)?,
            Err(error) => return Err(error.into()),
        }
        let canonical_directory = fs::canonicalize(&directory)?;
        if !canonical_directory.starts_with(&self.app_data_root) {
            return Err(VaultError::InvalidDataDirectory(directory));
        }
        let artifact_path = canonical_directory.join(format!("{record_id}{extension}"));
        let record_path = canonical_directory.join(format!("{record_id}.json"));
        write_new_file(&artifact_path, bytes)?;
        let record = format!(
            "{{\"id\":{},\"relative_path\":{},\"revision\":{},\"bytes\":{},\"path\":{},\"captured_at\":{},\"expected_revision\":{},\"current_revision\":{}}}\n",
            json_string(record_id),
            json_string(relative_path),
            json_string(revision),
            bytes.len(),
            json_string(&artifact_path.to_string_lossy()),
            json_string(&timestamp()),
            json_option_string(expected_revision),
            json_option_string(current_revision),
        );
        if let Err(error) = write_new_file(&record_path, record.as_bytes()) {
            let _ = fs::remove_file(&artifact_path);
            return Err(error.into());
        }
        Ok(artifact_path)
    }
}

fn replace_temporary(
    temporary_path: &Path,
    target_path: &Path,
    operation_id: &str,
) -> io::Result<()> {
    #[cfg(windows)]
    {
        if fs::symlink_metadata(target_path).is_ok() {
            // This backup-and-rename fallback is recoverable, but is not one
            // atomic namespace replacement.
            let file_name = target_path
                .file_name()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing target name"))?
                .to_string_lossy();
            let backup_path = target_path
                .parent()
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "missing target parent")
                })?
                .join(format!(".{file_name}.{operation_id}.backup"));
            fs::rename(target_path, &backup_path)?;
            if let Err(error) = fs::rename(temporary_path, target_path) {
                if let Err(restore_error) = fs::rename(&backup_path, target_path) {
                    return Err(io::Error::other(format!(
                        "replace failed: {error}; restoring previous file failed: {restore_error}"
                    )));
                }
                return Err(error);
            }
            // The previous bytes are already preserved in app-owned recovery
            // history. If Windows refuses to remove this backup, keep the new
            // target and treat the replacement as committed; reporting failure
            // here would leave callers believing the old bytes were restored.
            let _ = fs::remove_file(&backup_path);
            return Ok(());
        }
    }
    #[cfg(not(windows))]
    let _ = operation_id;
    fs::rename(temporary_path, target_path)
}

fn write_new_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = result {
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

fn next_operation_id() -> String {
    let ticks = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_OPERATION_ID.fetch_add(1, Ordering::Relaxed);
    format!("{}-{ticks}-{sequence}", std::process::id())
}

fn timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

fn json_option_string(value: Option<&str>) -> String {
    value.map_or_else(|| "null".to_owned(), json_string)
}

fn json_string(value: &str) -> String {
    let mut output = String::from("\"");
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            character if character <= '\u{1f}' => {
                write!(output, "\\u{:04x}", character as u32)
                    .expect("writing into a String cannot fail");
            }
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

fn normalize_relative_path(path: &Path) -> Result<PathBuf, VaultError> {
    let text = path.to_str().ok_or(VaultError::InvalidPath)?;
    let portable = text.replace('\\', "/");
    let normalized = PathBuf::from(portable);
    validate_relative_path(&normalized)?;
    Ok(normalized)
}

fn path_to_slashes(path: &Path) -> Result<String, VaultError> {
    Ok(path
        .to_str()
        .ok_or(VaultError::InvalidPath)?
        .replace('\\', "/"))
}

fn snapshot_directory(
    root: &Path,
    directory: &Path,
    output: &mut Vec<VaultSnapshotEntry>,
) -> Result<(), VaultError> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let relative_path = path
            .strip_prefix(root)
            .map_err(|_| VaultError::OutsideRoot(path.clone()))?
            .to_path_buf();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            let target = fs::read_link(&path)?;
            let target_bytes = target.as_os_str().as_encoded_bytes();
            output.push(VaultSnapshotEntry {
                relative_path,
                kind: VaultSnapshotEntryKind::Symlink,
                size_bytes: target_bytes.len() as u64,
                revision_sha256: sha256_hex(target_bytes),
                symlink_target: Some(target),
            });
        } else if file_type.is_dir() {
            snapshot_directory(root, &path, output)?;
        } else if file_type.is_file() {
            let (size_bytes, revision_sha256) = hash_file_streaming(&path)?;
            output.push(VaultSnapshotEntry {
                relative_path,
                kind: VaultSnapshotEntryKind::File,
                size_bytes,
                revision_sha256,
                symlink_target: None,
            });
        } else {
            return Err(VaultError::UnsupportedEntry(relative_path));
        }
    }
    Ok(())
}

fn hash_file_streaming(path: &Path) -> Result<(u64, String), VaultError> {
    let mut file = fs::File::open(path)?;
    let initial_size = file.metadata()?.len();
    let mut digest = Sha256::new();
    let mut size_bytes = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size_bytes = size_bytes
            .checked_add(count as u64)
            .ok_or(VaultError::SnapshotChanged)?;
        digest.update(&buffer[..count]);
    }
    if size_bytes != initial_size || file.metadata()?.len() != initial_size {
        return Err(VaultError::SnapshotChanged);
    }
    Ok((size_bytes, sha256_digest_hex(digest)))
}

fn snapshot_revision(entries: &[VaultSnapshotEntry]) -> String {
    let mut digest = Sha256::new();
    digest.update(b"openobsidian-vault-snapshot-v1");
    for entry in entries {
        digest.update([match entry.kind {
            VaultSnapshotEntryKind::File => 1,
            VaultSnapshotEntryKind::Symlink => 2,
        }]);
        update_hash_field(
            &mut digest,
            entry.relative_path.as_os_str().as_encoded_bytes(),
        );
        update_hash_field(&mut digest, &entry.size_bytes.to_be_bytes());
        update_hash_field(&mut digest, entry.revision_sha256.as_bytes());
        if let Some(target) = &entry.symlink_target {
            update_hash_field(&mut digest, target.as_os_str().as_encoded_bytes());
        }
    }
    sha256_digest_hex(digest)
}

fn update_hash_field(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
}

fn rename_preview_identity(snapshot: &str, old_path: &str, new_path: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"openobsidian-rename-preview-v1");
    update_hash_field(&mut digest, snapshot.as_bytes());
    update_hash_field(&mut digest, old_path.as_bytes());
    update_hash_field(&mut digest, new_path.as_bytes());
    sha256_digest_hex(digest)
}

fn sha256_digest_hex(digest: Sha256) -> String {
    let digest = digest.finalize();
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut output, "{byte:02x}").expect("writing into a String cannot fail");
    }
    output
}

fn scan_directory(
    root: &Path,
    directory: &Path,
    output: &mut Vec<VaultEntry>,
) -> Result<(), VaultError> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        // Do not follow symlinks during a vault scan.
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            // Trashed notes must not reappear as live vault notes.
            if directory == root && entry.file_name().as_os_str() == OsStr::new(".trash") {
                continue;
            }
            scan_directory(root, &path, output)?;
        } else if file_type.is_file()
            && path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        {
            output.push(VaultEntry {
                relative_path: path
                    .strip_prefix(root)
                    .map_err(|_| VaultError::OutsideRoot(path.clone()))?
                    .to_path_buf(),
            });
        }
    }
    Ok(())
}

fn validate_relative_path(path: &Path) -> Result<(), VaultError> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(VaultError::InvalidPath);
    }
    #[cfg(windows)]
    if path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .any(windows_reserved_segment)
    {
        return Err(VaultError::WindowsReservedPath(path.to_path_buf()));
    }
    Ok(())
}

#[cfg(windows)]
fn windows_reserved_segment(segment: &str) -> bool {
    if segment.contains(':') {
        return true;
    }
    let trimmed = segment.trim_end_matches([' ', '.']);
    let base_name = trimmed.split('.').next().unwrap_or_default();
    let normalized = base_name.to_ascii_uppercase();
    matches!(normalized.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (normalized.len() == 4
            && (normalized.starts_with("COM") || normalized.starts_with("LPT"))
            && matches!(normalized.as_bytes()[3], b'1'..=b'9'))
}

/// The lowercase hexadecimal SHA-256 of `bytes`, the form file revisions take.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(bytes);
    sha256_digest_hex(digest)
}

#[cfg(test)]
mod tests {
    use super::{
        AppearanceMode, HotkeyBinding, LinkKind, LinkReference, MAX_NOTE_SOURCE_PREVIEW_BYTES,
        MAX_NOTE_TRANSCLUSION_SOURCE_BYTES, MarkdownSource, TransclusionBlockReason,
        VaultCreateRequest, VaultError, VaultHistoryKind, VaultNoteEmbedDisposition, VaultRoot,
        VaultStore, VaultStyleAssetKind, VaultWriteRequest, create_temporary_name, sha256_hex,
    };
    use openobsidian_doc::MergeStatus;
    use serde_json::Value;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    const C03_RENAME_FIXTURE: &str = include_str!("../../../fixtures/rename-plan.json");
    const SYNC_ATOMIC_WRITE_FIXTURE: &str =
        include_str!("../../../fixtures/sync-atomic-write.json");
    const SYNC_INTERRUPTED_WRITE_FIXTURE: &str =
        include_str!("../../../fixtures/sync-interrupted-write.json");
    const SYNC_REVISION_MERGE_FIXTURE: &str =
        include_str!("../../../fixtures/sync-revision-merge.json");
    const SYNC_FAILURE_MATRIX_FIXTURE: &str =
        include_str!("../../../fixtures/vault-safety-failure-matrix.json");
    const CONFIGURATION_INVENTORY_FIXTURE: &str =
        include_str!("../../../fixtures/configuration-inventory.json");

    static NEXT_TEMP_DIR_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let temp_root = std::env::temp_dir();
            loop {
                let id = NEXT_TEMP_DIR_ID.fetch_add(1, Ordering::Relaxed);
                let path =
                    temp_root.join(format!("openobsidian-vault-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("creating test vault {}: {error}", path.display()),
                }
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn embed_reference(source: &str, target: &str) -> LinkReference {
        MarkdownSource::parse(source.as_bytes().to_vec())
            .unwrap()
            .extract_links()
            .into_iter()
            .find(|reference| reference.kind == LinkKind::Embed && reference.target == target)
            .unwrap_or_else(|| panic!("expected embed reference to {target}"))
    }

    fn history_artifact_bytes(directory: &Path, suffix: &str) -> Vec<u8> {
        fs::read_dir(directory)
            .unwrap_or_else(|error| panic!("reading {}: {error}", directory.display()))
            .map(Result::unwrap)
            .find(|entry| entry.file_name().to_string_lossy().ends_with(suffix))
            .map(|entry| fs::read(entry.path()).unwrap())
            .unwrap_or_else(|| panic!("missing {suffix} artifact in {}", directory.display()))
    }

    fn history_artifact_bytes_for_path(
        directory: &Path,
        suffix: &str,
        relative_path: &str,
    ) -> Vec<u8> {
        for entry in fs::read_dir(directory)
            .unwrap_or_else(|error| panic!("reading {}: {error}", directory.display()))
            .map(Result::unwrap)
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == std::ffi::OsStr::new("json"))
            })
        {
            let record: Value = serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap();
            if record["relative_path"] != relative_path {
                continue;
            }
            let Some(path) = record["path"].as_str() else {
                continue;
            };
            if Path::new(path)
                .file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(suffix))
            {
                return fs::read(path).unwrap();
            }
        }
        panic!(
            "missing {suffix} artifact for {relative_path} in {}",
            directory.display()
        );
    }

    fn journal_entries(app_data_root: &Path) -> Vec<Value> {
        fs::read_to_string(app_data_root.join("journal.jsonl"))
            .unwrap()
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    fn rgba_png(rgba: [u8; 4]) -> Vec<u8> {
        use image::ImageEncoder as _;

        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&rgba, 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        bytes
    }

    #[test]
    fn note_source_preview_is_bounded_and_preserves_the_original_prefix() {
        let temp = TempDir::new();
        let vault_path = temp.0.join("vault");
        fs::create_dir(&vault_path).unwrap();
        let original = (0..MAX_NOTE_SOURCE_PREVIEW_BYTES + 37)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        fs::write(vault_path.join("Large.md"), &original).unwrap();
        let vault = VaultRoot::open(&vault_path).unwrap();
        let before = vault.snapshot().unwrap();

        let preview = vault.read_preview("Large.md").unwrap();

        assert_eq!(
            preview.source.as_bytes(),
            &original[..MAX_NOTE_SOURCE_PREVIEW_BYTES]
        );
        assert_eq!(preview.total_size_bytes, original.len() as u64);
        assert!(preview.truncated);
        assert!(preview.revision_sha256.is_none());
        assert_eq!(vault.snapshot().unwrap(), before);
    }

    #[test]
    fn complete_note_source_preview_carries_a_revision_for_its_exact_bytes() {
        let temp = TempDir::new();
        let vault_path = temp.0.join("vault");
        fs::create_dir(&vault_path).unwrap();
        let original = b"\xef\xbb\xbf# Checklist\r\n- [ ] Keep CRLF\r\n";
        fs::write(vault_path.join("Tasks.md"), original).unwrap();
        let vault = VaultRoot::open(&vault_path).unwrap();

        let preview = vault.read_preview("Tasks.md").unwrap();

        assert_eq!(preview.source.as_bytes(), original);
        assert!(!preview.truncated);
        assert_eq!(preview.revision_sha256, Some(sha256_hex(original)));
    }

    #[test]
    fn bounded_preview_omits_revision_when_the_requested_limit_truncates_the_file() {
        let temp = TempDir::new();
        let vault_path = temp.0.join("vault");
        fs::create_dir(&vault_path).unwrap();
        let original = (0..128).map(|index| index as u8).collect::<Vec<_>>();
        fs::write(vault_path.join("Board.canvas"), &original).unwrap();
        let vault = VaultRoot::open(&vault_path).unwrap();
        let before = vault.snapshot().unwrap();

        let preview = vault.read_preview_with_limit("Board.canvas", 64).unwrap();

        assert_eq!(preview.source.as_bytes(), &original[..64]);
        assert_eq!(preview.total_size_bytes, original.len() as u64);
        assert!(preview.truncated);
        assert!(preview.revision_sha256.is_none());
        assert_eq!(vault.snapshot().unwrap(), before);
    }

    #[test]
    fn bounded_preview_returns_complete_content_and_revision_above_the_note_default() {
        let temp = TempDir::new();
        let vault_path = temp.0.join("vault");
        fs::create_dir(&vault_path).unwrap();
        let original = (0..MAX_NOTE_SOURCE_PREVIEW_BYTES + 37)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        fs::write(vault_path.join("Board.canvas"), &original).unwrap();
        let vault = VaultRoot::open(&vault_path).unwrap();

        let preview = vault
            .read_preview_with_limit("Board.canvas", original.len())
            .unwrap();

        assert_eq!(preview.source.as_bytes(), original);
        assert_eq!(preview.total_size_bytes, original.len() as u64);
        assert!(!preview.truncated);
        assert_eq!(preview.revision_sha256, Some(sha256_hex(&original)));
    }

    #[test]
    fn external_file_resolution_returns_original_bytes_and_denies_unsafe_paths() {
        let temp = TempDir::new();
        let vault_path = temp.0.join("vault");
        let attachments = vault_path.join("Attachments");
        fs::create_dir_all(&attachments).unwrap();
        let binary_bytes = [0, 255, 7, 10, 128];
        let binary_path = attachments.join("unknown.dat");
        fs::write(&binary_path, binary_bytes).unwrap();
        fs::create_dir(vault_path.join("Folder")).unwrap();
        let outside_path = temp.0.join("outside.dat");
        fs::write(&outside_path, b"outside vault").unwrap();

        let vault = VaultRoot::open(&vault_path).unwrap();
        let before = vault.snapshot().unwrap();
        let resolved = vault
            .resolve_regular_file_path("Attachments/unknown.dat")
            .unwrap();

        assert_eq!(resolved, fs::canonicalize(&binary_path).unwrap());
        assert_eq!(fs::read(&resolved).unwrap(), binary_bytes);
        assert_eq!(
            sha256_hex(&fs::read(&resolved).unwrap()),
            sha256_hex(&binary_bytes)
        );
        assert_eq!(vault.snapshot().unwrap(), before);
        assert!(vault.resolve_regular_file_path("Missing.dat").is_err());
        assert!(vault.resolve_regular_file_path("Folder").is_err());
        assert!(vault.resolve_regular_file_path("../outside.dat").is_err());

        let symlink_path = attachments.join("external.dat");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_path, &symlink_path).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&outside_path, &symlink_path).unwrap();
        assert!(matches!(
            vault.resolve_regular_file_path("Attachments/external.dat"),
            Err(VaultError::Symlink(_))
        ));
    }

    #[test]
    fn note_embed_resolution_slices_markdown_and_decodes_bounded_raster_attachments() {
        let temp = TempDir::new();
        let index_bytes = b"![[Notes/Target#Details]]\n![[Images/photo.png]]\n";
        let target_bytes = b"# Target\r\n\r\n## Details\r\nbody\r\n## End\r\nignored\r\n";
        fs::create_dir_all(temp.0.join("Notes")).unwrap();
        fs::create_dir_all(temp.0.join("Images")).unwrap();
        fs::write(temp.0.join("Index.md"), index_bytes).unwrap();
        fs::write(temp.0.join("Notes/Target.md"), target_bytes).unwrap();
        let image_bytes = rgba_png([255, 0, 0, 255]);
        fs::write(temp.0.join("Images/photo.png"), &image_bytes).unwrap();

        let vault = VaultRoot::open(&temp.0).unwrap();
        let index = std::str::from_utf8(index_bytes).unwrap();
        let target_reference = embed_reference(index, "Notes/Target");
        let target = vault
            .resolve_note_embed("Index.md", &target_reference, 0, &["Index.md".to_owned()])
            .unwrap();

        assert_eq!(
            target.resolution.status,
            super::LinkResolutionStatus::Resolved
        );
        assert_eq!(
            target.disposition,
            VaultNoteEmbedDisposition::Included(super::TransclusionGuard {
                next_depth: 1,
                chain: vec!["Index.md".to_owned(), "Notes/Target.md".to_owned()],
            })
        );
        assert_eq!(
            target.slice.unwrap().text.as_deref(),
            Some("## Details\nbody")
        );

        let attachment_reference = embed_reference(index, "Images/photo.png");
        let attachment = vault
            .resolve_note_embed(
                "Index.md",
                &attachment_reference,
                0,
                &["Index.md".to_owned()],
            )
            .unwrap();
        assert_eq!(
            attachment.resolution.status,
            super::LinkResolutionStatus::Resolved
        );
        assert_eq!(
            attachment.resolution.target.as_deref(),
            Some("Images/photo.png")
        );
        let VaultNoteEmbedDisposition::Attachment(image) = attachment.disposition else {
            panic!("a valid in-budget PNG should produce a decoded attachment preview");
        };
        assert_eq!(image.revision_sha256, sha256_hex(&image_bytes));
        assert_eq!((image.width, image.height), (1, 1));
        assert_eq!(image.rgba_bytes, vec![255, 0, 0, 255]);
        assert_eq!(fs::read(temp.0.join("Index.md")).unwrap(), index_bytes);
        assert_eq!(
            fs::read(temp.0.join("Notes/Target.md")).unwrap(),
            target_bytes
        );
    }

    #[test]
    fn note_embed_report_limits_raster_attachment_count() {
        let temp = TempDir::new();
        let mut index_bytes = String::new();
        for _ in 0..=super::MAX_REPORT_INLINE_IMAGES {
            index_bytes.push_str("![[Images/photo.png]]\n");
        }
        fs::create_dir_all(temp.0.join("Images")).unwrap();
        fs::write(temp.0.join("Index.md"), index_bytes).unwrap();
        fs::write(temp.0.join("Images/photo.png"), rgba_png([0, 255, 0, 255])).unwrap();

        let vault = VaultRoot::open(&temp.0).unwrap();
        let report = vault.resolve_note_embeds_for_note("Index.md").unwrap();

        assert_eq!(report.embeds.len(), super::MAX_REPORT_INLINE_IMAGES + 1);
        assert!(
            report.embeds[..super::MAX_REPORT_INLINE_IMAGES]
                .iter()
                .all(|node| matches!(
                    node.resolution.disposition,
                    VaultNoteEmbedDisposition::Attachment(_)
                ))
        );
        let last = report.embeds.last().unwrap();
        assert_eq!(
            last.resolution.resolution.status,
            super::LinkResolutionStatus::Resolved
        );
        assert_eq!(
            last.resolution.disposition,
            VaultNoteEmbedDisposition::NotRendered
        );
    }

    #[test]
    fn oversized_raster_attachment_remains_resolved_but_is_not_decoded() {
        let temp = TempDir::new();
        fs::create_dir(temp.0.join("Images")).unwrap();
        fs::write(temp.0.join("Index.md"), b"![[Images/large.png]]\n").unwrap();
        fs::write(
            temp.0.join("Images/large.png"),
            vec![0; super::MAX_INLINE_IMAGE_SOURCE_BYTES as usize + 1],
        )
        .unwrap();

        let vault = VaultRoot::open(&temp.0).unwrap();
        let reference = embed_reference("![[Images/large.png]]", "Images/large.png");
        let result = vault
            .resolve_note_embed("Index.md", &reference, 0, &["Index.md".to_owned()])
            .unwrap();

        assert_eq!(
            result.resolution.status,
            super::LinkResolutionStatus::Resolved
        );
        assert_eq!(
            result.resolution.target.as_deref(),
            Some("Images/large.png")
        );
        assert_eq!(result.disposition, VaultNoteEmbedDisposition::NotRendered);
    }

    #[test]
    fn note_embed_guards_run_before_bounded_target_reads() {
        let temp = TempDir::new();
        let index_bytes = b"![[Huge]]\n";
        let oversized = vec![b'x'; MAX_NOTE_TRANSCLUSION_SOURCE_BYTES + 1];
        fs::write(temp.0.join("Index.md"), index_bytes).unwrap();
        fs::write(temp.0.join("Huge.md"), &oversized).unwrap();

        let vault = VaultRoot::open(&temp.0).unwrap();
        let reference = embed_reference(std::str::from_utf8(index_bytes).unwrap(), "Huge");
        let cyclic = vault
            .resolve_note_embed(
                "Index.md",
                &reference,
                0,
                &["Index.md".to_owned(), "Huge.md".to_owned()],
            )
            .unwrap();
        assert_eq!(
            cyclic.disposition,
            VaultNoteEmbedDisposition::Blocked(TransclusionBlockReason::Cycle)
        );

        let too_deep = vault
            .resolve_note_embed("Index.md", &reference, 3, &["Index.md".to_owned()])
            .unwrap();
        assert_eq!(
            too_deep.disposition,
            VaultNoteEmbedDisposition::Blocked(TransclusionBlockReason::Depth)
        );

        assert!(matches!(
            vault.resolve_note_embed("Index.md", &reference, 0, &["Index.md".to_owned()]),
            Err(VaultError::TransclusionSourceTooLarge(path)) if path == std::path::Path::new("Huge.md")
        ));
    }

    #[test]
    fn ambiguous_markdown_embeds_are_disambiguated_by_subpath() {
        let temp = TempDir::new();
        fs::create_dir_all(temp.0.join("Notes")).unwrap();
        fs::create_dir_all(temp.0.join("Archive")).unwrap();
        fs::write(temp.0.join("Index.md"), b"![[Target#Details]]\n").unwrap();
        fs::write(
            temp.0.join("Notes/Target.md"),
            b"# Target\n## Details\nselected\n",
        )
        .unwrap();
        fs::write(
            temp.0.join("Archive/Target.md"),
            b"# Target\n## Other\nnot selected\n",
        )
        .unwrap();

        let vault = VaultRoot::open(&temp.0).unwrap();
        let reference = embed_reference("![[Target#Details]]", "Target");
        let result = vault
            .resolve_note_embed("Index.md", &reference, 0, &["Index.md".to_owned()])
            .unwrap();

        assert_eq!(
            result.resolution.status,
            super::LinkResolutionStatus::Resolved
        );
        assert_eq!(result.resolution.target.as_deref(), Some("Notes/Target.md"));
        assert_eq!(
            result.slice.unwrap().text.as_deref(),
            Some("## Details\nselected\n")
        );
    }

    #[test]
    fn note_embed_tree_omits_entries_after_its_node_budget() {
        let temp = TempDir::new();
        let mut index_source = String::new();
        for number in 0..=super::MAX_NOTE_TRANSCLUSION_TREE_NODES {
            index_source.push_str(&format!("![[Target{number}]]\n"));
            fs::write(
                temp.0.join(format!("Target{number}.md")),
                format!("# Target {number}\n"),
            )
            .unwrap();
        }
        fs::write(temp.0.join("Index.md"), index_source).unwrap();

        let vault = VaultRoot::open(&temp.0).unwrap();
        let report = vault.resolve_note_embeds_for_note("Index.md").unwrap();

        assert_eq!(report.embeds.len(), super::MAX_NOTE_TRANSCLUSION_TREE_NODES);
        assert!(report.truncated);
        assert_eq!(
            report.snapshot_sha256,
            vault.snapshot().unwrap().revision_sha256
        );
    }

    #[test]
    fn scans_and_reads_without_changing_vault_bytes() {
        let temp = TempDir::new();
        let note = temp.0.join("nested").join("note.MD");
        fs::create_dir_all(note.parent().unwrap()).unwrap();
        let bytes = b"\xef\xbb\xbf# Note\r\nunknown: untouched\r\n";
        fs::write(&note, bytes).unwrap();

        let vault = VaultRoot::open(&temp.0).unwrap();
        let entries = vault.scan_markdown().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].relative_path, PathBuf::from("nested/note.MD"));
        assert_eq!(
            vault.read("nested/note.MD").unwrap().document.as_bytes(),
            bytes
        );
        assert_eq!(fs::read(note).unwrap(), bytes);
    }

    #[test]
    fn rejects_parent_traversal_before_reading() {
        let temp = TempDir::new();
        let vault = VaultRoot::open(&temp.0).unwrap();
        assert!(vault.read("../outside.md").is_err());
    }

    #[test]
    fn snapshots_hash_all_regular_files_and_notice_content_changes() {
        let temp = TempDir::new();
        let note = temp.0.join("note.md");
        let asset = temp.0.join("asset.bin");
        fs::write(&note, b"# Note\r\n").unwrap();
        fs::write(&asset, [0, 255, 7, 10]).unwrap();

        let vault = VaultRoot::open(&temp.0).unwrap();
        let before = vault.snapshot().unwrap();
        assert_eq!(before.entries.len(), 2);
        assert_ne!(
            before.entries[0].revision_sha256,
            before.entries[1].revision_sha256
        );

        fs::write(&asset, [0, 255, 7, 11]).unwrap();
        let after = vault.snapshot().unwrap();
        assert_ne!(before.revision_sha256, after.revision_sha256);
    }

    #[test]
    fn discovers_configuration_folders_and_json_objects_without_changing_vault_bytes() {
        let fixture: Value = serde_json::from_str(CONFIGURATION_INVENTORY_FIXTURE)
            .expect("configuration inventory fixture must be valid JSON");
        let temp = TempDir::new();
        for directory in fixture["directories"].as_array().unwrap() {
            fs::create_dir_all(temp.0.join(directory.as_str().unwrap())).unwrap();
        }
        let files = fixture["files"].as_array().unwrap();
        for file in files {
            let relative_path = file["relative_path"].as_str().unwrap();
            let path = temp.0.join(relative_path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let bytes = if let Some(source) = file["source"].as_str() {
                source.as_bytes().to_vec()
            } else {
                file["bytes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|byte| byte.as_u64().unwrap() as u8)
                    .collect()
            };
            fs::write(path, bytes).unwrap();
        }

        let vault = VaultRoot::open(&temp.0).unwrap();
        let before = vault.snapshot().unwrap();
        let discovered = vault.discover_configuration().unwrap();
        let after = vault.snapshot().unwrap();
        let expected = &fixture["expected"];

        assert_eq!(
            discovered.folders,
            expected["folders"]
                .as_array()
                .unwrap()
                .iter()
                .map(|folder| folder.as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        );
        let expected_paths = expected["json_paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| path.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            discovered.json.keys().cloned().collect::<Vec<_>>(),
            expected_paths
        );
        for relative_path in &expected_paths {
            let fixture_file = files
                .iter()
                .find(|file| file["relative_path"] == relative_path.as_str())
                .expect("expected JSON path must exist in the fixture");
            let source_bytes = fixture_file["source"].as_str().unwrap().as_bytes();
            let entry = &discovered.json[relative_path];
            let source_value: Value = serde_json::from_slice(source_bytes).unwrap();
            assert_eq!(entry.raw_bytes.as_slice(), source_bytes);
            assert_eq!(Value::Object(entry.object.clone()), source_value);
        }
        assert_eq!(
            discovered.json[".obsidian/app.json"].object["unknownFutureKey"]["keep"],
            serde_json::json!([1, 2])
        );
        let expected_app_settings_paths = expected["app_settings_paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| path.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            discovered.app_settings.keys().cloned().collect::<Vec<_>>(),
            expected_app_settings_paths
        );
        assert_eq!(
            discovered.app_settings[".obsidian/app.json"].show_line_number,
            Some(true)
        );
        assert_eq!(
            discovered.app_settings[".obsidian-mobile/app.json"].show_line_number,
            Some(false)
        );
        assert_eq!(
            discovered.json[".obsidian-mobile/app.json"].object["futureMobileOption"],
            serde_json::json!("keep")
        );
        assert!(
            !discovered
                .app_settings
                .contains_key(".obsidian/plugins/sample/app.json")
        );
        assert!(
            discovered
                .json
                .contains_key(".obsidian/plugins/sample/app.json")
        );
        let expected_hotkeys_paths = expected["hotkeys_paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| path.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            discovered.hotkeys.keys().cloned().collect::<Vec<_>>(),
            expected_hotkeys_paths
        );
        let desktop_hotkeys = &discovered.hotkeys[".obsidian/hotkeys.json"];
        assert_eq!(
            desktop_hotkeys.command_bindings["editor:open-settings"],
            vec![
                HotkeyBinding {
                    modifiers: vec!["Mod".to_owned(), "Shift".to_owned()],
                    key: "K".to_owned(),
                },
                HotkeyBinding {
                    modifiers: vec!["Ctrl".to_owned(), "Meta".to_owned(), "Alt".to_owned()],
                    key: "ArrowDown".to_owned(),
                },
            ]
        );
        assert!(desktop_hotkeys.command_bindings["plugin:quick-action"].is_empty());
        assert_eq!(
            desktop_hotkeys.command_bindings["future:unknown-modifier"][0],
            HotkeyBinding {
                modifiers: vec!["Hyper".to_owned()],
                key: "PageDown".to_owned(),
            }
        );
        assert_eq!(
            desktop_hotkeys.command_bindings["future:unknown-modifier"][1],
            HotkeyBinding {
                modifiers: vec!["Alt".to_owned()],
                key: "ArrowUp".to_owned(),
            }
        );
        assert!(
            !desktop_hotkeys
                .command_bindings
                .contains_key("malformed-command")
        );
        assert_eq!(
            discovered.json[".obsidian/hotkeys.json"].object["future:unknown-modifier"][0]["futureBindingField"],
            true
        );
        assert_eq!(
            discovered.json[".obsidian/hotkeys.json"].object["future:unknown-modifier"][1]["modifiers"]
                [1],
            7
        );
        let mobile_hotkeys = &discovered.hotkeys[".obsidian-mobile/hotkeys.json"];
        assert_eq!(
            mobile_hotkeys.command_bindings["editor:open-settings"],
            vec![HotkeyBinding {
                modifiers: vec!["Shift".to_owned()],
                key: "K".to_owned(),
            }]
        );
        assert!(mobile_hotkeys.command_bindings["editor:other"].is_empty());
        assert!(
            !discovered
                .hotkeys
                .contains_key(".obsidian/plugins/sample/hotkeys.json")
        );
        assert!(
            discovered
                .json
                .contains_key(".obsidian/plugins/sample/hotkeys.json")
        );
        let expected_template_settings_paths = expected["template_settings_paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| path.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            discovered
                .template_settings
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            expected_template_settings_paths
        );
        assert_eq!(
            discovered.template_settings[".obsidian/templates.json"].folder,
            "Templates"
        );
        assert!(
            discovered.template_settings[".obsidian/templates.json"]
                .issues
                .is_empty()
        );
        assert_eq!(
            discovered.template_settings[".obsidian-mobile/templates.json"].folder,
            "Mobile Templates"
        );
        assert_eq!(
            discovered.json[".obsidian/templates.json"].object["futureTemplateOption"]["keep"],
            serde_json::json!(true)
        );
        assert!(
            !discovered
                .template_settings
                .contains_key(".obsidian/plugins/sample/templates.json")
        );
        assert!(
            discovered
                .json
                .contains_key(".obsidian/plugins/sample/templates.json")
        );

        let expected_daily_note_settings_paths = expected["daily_note_settings_paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| path.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            discovered
                .daily_note_settings
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            expected_daily_note_settings_paths
        );
        let desktop_daily_notes = &discovered.daily_note_settings[".obsidian/daily-notes.json"];
        assert_eq!(desktop_daily_notes.folder, "Daily");
        assert_eq!(desktop_daily_notes.format, "YYYY/MM/YYYY-MM-DD");
        assert_eq!(
            desktop_daily_notes.template.as_deref(),
            Some("Templates/Daily.md")
        );
        assert!(desktop_daily_notes.issues.is_empty());
        assert_eq!(
            discovered.json[".obsidian/daily-notes.json"].object["futureDailyNoteOption"],
            serde_json::json!("keep")
        );
        let mobile_daily_notes =
            &discovered.daily_note_settings[".obsidian-mobile/daily-notes.json"];
        assert_eq!(mobile_daily_notes.folder, "Mobile Daily");
        assert_eq!(mobile_daily_notes.format, "DD-MM-YYYY");
        assert_eq!(
            mobile_daily_notes.template.as_deref(),
            Some("Mobile/Templates/Daily.md")
        );
        assert!(
            !discovered
                .daily_note_settings
                .contains_key(".obsidian/plugins/sample/daily-notes.json")
        );
        assert!(
            discovered
                .json
                .contains_key(".obsidian/plugins/sample/daily-notes.json")
        );
        let appearance = &discovered.appearance[".obsidian-mobile/appearance.json"];
        assert_eq!(appearance.mode, AppearanceMode::Dark);
        assert_eq!(appearance.css_theme.as_deref(), Some("Custom"));
        assert_eq!(
            appearance.enabled_css_snippets,
            vec!["Minimal".to_owned(), "Readable".to_owned()]
        );
        assert_eq!(appearance.accent_color.as_deref(), Some("#3366ff"));
        assert_eq!(appearance.base_font_size, Some(15.0));
        let selected_theme = discovered.matching_styles(
            ".obsidian-mobile",
            VaultStyleAssetKind::Theme,
            appearance
                .css_theme
                .as_deref()
                .expect("fixture theme is selected"),
        );
        assert_eq!(selected_theme.len(), 1);
        assert_eq!(
            selected_theme[0].relative_path,
            ".obsidian-mobile/themes/Custom.css"
        );
        let selected_snippet = appearance
            .enabled_css_snippets
            .iter()
            .find(|name| name.as_str() == "Readable")
            .expect("fixture enables the readable snippet");
        assert_eq!(
            discovered.matching_styles(
                ".obsidian-mobile",
                VaultStyleAssetKind::Snippet,
                selected_snippet
            )[0]
            .relative_path,
            ".obsidian-mobile/snippets/Readable.css"
        );
        let expected_style_assets = expected["style_assets"].as_array().unwrap();
        assert_eq!(discovered.styles.len(), expected_style_assets.len());
        for (style, expected_style) in discovered.styles.iter().zip(expected_style_assets) {
            let relative_path = expected_style["relative_path"].as_str().unwrap();
            assert_eq!(style.relative_path, relative_path);
            assert_eq!(
                style.kind,
                match expected_style["kind"].as_str().unwrap() {
                    "theme" => VaultStyleAssetKind::Theme,
                    "snippet" => VaultStyleAssetKind::Snippet,
                    unknown => panic!("unknown fixture style kind {unknown}"),
                }
            );
            assert_eq!(
                style.display_name(),
                expected_style["display_name"].as_str().unwrap()
            );
            let fixture_file = files
                .iter()
                .find(|file| file["relative_path"] == relative_path)
                .expect("expected style path must exist in the fixture");
            let source_bytes = fixture_file["source"].as_str().unwrap().as_bytes();
            assert_eq!(style.raw_bytes.as_slice(), source_bytes);
            assert_eq!(style.sha256, expected_style["sha256"].as_str().unwrap());
            assert_eq!(style.sha256, sha256_hex(source_bytes));
        }
        let desktop_minimal =
            discovered.matching_styles(".obsidian", VaultStyleAssetKind::Theme, "  minimal  ");
        assert_eq!(desktop_minimal.len(), 2);
        assert_eq!(
            desktop_minimal[0].relative_path,
            ".obsidian/themes/Minimal.css"
        );
        assert_eq!(
            desktop_minimal[1].relative_path,
            ".obsidian/themes/Minimal/theme.css"
        );
        let solarized =
            discovered.matching_styles(".obsidian", VaultStyleAssetKind::Theme, "Solarized");
        assert_eq!(solarized.len(), 1);
        assert_eq!(
            solarized[0].relative_path,
            ".obsidian/themes/Solarized/theme.css"
        );
        let mobile_minimal =
            discovered.matching_styles(".obsidian-mobile", VaultStyleAssetKind::Theme, "MINIMAL");
        assert_eq!(mobile_minimal.len(), 1);
        assert_eq!(
            mobile_minimal[0].relative_path,
            ".obsidian-mobile/themes/Minimal.css"
        );
        assert!(
            discovered
                .matching_styles(".obsidian-mobile", VaultStyleAssetKind::Snippet, "outline")
                .is_empty()
        );
        assert!(
            discovered
                .matching_styles(
                    "not-a-configuration-folder",
                    VaultStyleAssetKind::Theme,
                    "Minimal"
                )
                .is_empty()
        );
        let readable = discovered
            .styles
            .iter()
            .find(|style| style.relative_path == ".obsidian-mobile/snippets/Readable.css")
            .unwrap();
        assert_eq!(readable.analysis.selectors, vec!["body".to_owned()]);
        assert!(readable.analysis.safety.static_precheck_passed);
        assert_eq!(before, after);
    }

    #[test]
    fn empty_configuration_discovery_does_not_create_vault_entries() {
        let temp = TempDir::new();
        let vault = VaultRoot::open(&temp.0).unwrap();
        let before = vault.snapshot().unwrap();

        let discovered = vault.discover_configuration().unwrap();

        assert!(discovered.folders.is_empty());
        assert!(discovered.json.is_empty());
        assert!(discovered.template_settings.is_empty());
        assert!(discovered.daily_note_settings.is_empty());
        assert!(discovered.styles.is_empty());
        assert_eq!(before, vault.snapshot().unwrap());
        assert!(!temp.0.join(".obsidian").exists());
    }

    #[test]
    fn configuration_discovery_skips_symlinked_roots_and_descendants() {
        let temp = TempDir::new();
        let vault_path = temp.0.join("vault");
        let outside_path = temp.0.join("outside");
        fs::create_dir_all(vault_path.join(".obsidian/plugins")).unwrap();
        fs::create_dir_all(vault_path.join(".obsidian/themes")).unwrap();
        fs::create_dir_all(vault_path.join(".obsidian/themes/linked-file-theme")).unwrap();
        fs::create_dir_all(vault_path.join(".obsidian/snippets")).unwrap();
        fs::create_dir_all(vault_path.join(".obsidian-mobile")).unwrap();
        fs::create_dir_all(outside_path.join("plugin")).unwrap();
        fs::write(
            vault_path.join(".obsidian/app.json"),
            b"{\"inside\":true}\n",
        )
        .unwrap();
        let outside_bytes = b"{\"outside\":true}\n";
        fs::write(outside_path.join("linked.json"), outside_bytes).unwrap();
        fs::write(outside_path.join("plugin/data.json"), outside_bytes).unwrap();
        let outside_theme_bytes = b"body { color: red; }\n";
        let outside_snippet_bytes = b"body { color: blue; }\n";
        fs::write(outside_path.join("theme.css"), outside_theme_bytes).unwrap();
        fs::write(outside_path.join("snippet.css"), outside_snippet_bytes).unwrap();

        let file_link = vault_path.join(".obsidian/plugins/linked.json");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside_path.join("linked.json"), &file_link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(outside_path.join("linked.json"), &file_link).unwrap();

        let nested_directory_link = vault_path.join(".obsidian/plugins/linked-plugin");
        let nested_directory_link_created =
            create_directory_symlink(&outside_path.join("plugin"), &nested_directory_link).is_ok();
        let root_directory_link = vault_path.join(".obsidian-external");
        let root_directory_link_created =
            create_directory_symlink(&outside_path, &root_directory_link).is_ok();
        let linked_theme_directory = vault_path.join(".obsidian/themes/linked-theme");
        let linked_theme_directory_created =
            create_directory_symlink(&outside_path, &linked_theme_directory).is_ok();
        let themes_directory_link = vault_path.join(".obsidian-mobile/themes");
        let themes_directory_link_created =
            create_directory_symlink(&outside_path, &themes_directory_link).is_ok();
        let theme_file_link = vault_path.join(".obsidian/themes/linked-file-theme/theme.css");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside_path.join("theme.css"), &theme_file_link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(outside_path.join("theme.css"), &theme_file_link)
            .unwrap();
        let style_file_link = vault_path.join(".obsidian/snippets/linked.css");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside_path.join("snippet.css"), &style_file_link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(outside_path.join("snippet.css"), &style_file_link)
            .unwrap();

        let vault = VaultRoot::open(&vault_path).unwrap();
        let before = vault.snapshot().unwrap();
        let discovered = vault.discover_configuration().unwrap();

        assert_eq!(
            discovered.folders,
            vec![".obsidian".to_owned(), ".obsidian-mobile".to_owned()]
        );
        assert!(discovered.json.contains_key(".obsidian/app.json"));
        assert!(
            !discovered
                .json
                .contains_key(".obsidian/plugins/linked.json")
        );
        assert!(
            !discovered
                .json
                .contains_key(".obsidian/plugins/linked-plugin/data.json")
        );
        assert!(discovered.styles.is_empty());
        assert_eq!(
            fs::read(outside_path.join("linked.json")).unwrap(),
            outside_bytes
        );
        assert_eq!(
            fs::read(outside_path.join("plugin/data.json")).unwrap(),
            outside_bytes
        );
        assert_eq!(
            fs::read(outside_path.join("theme.css")).unwrap(),
            outside_theme_bytes
        );
        assert_eq!(
            fs::read(outside_path.join("snippet.css")).unwrap(),
            outside_snippet_bytes
        );
        assert_eq!(before, vault.snapshot().unwrap());
        if nested_directory_link_created {
            assert!(
                fs::symlink_metadata(nested_directory_link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        if root_directory_link_created {
            assert!(
                fs::symlink_metadata(root_directory_link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        if themes_directory_link_created {
            assert!(
                fs::symlink_metadata(themes_directory_link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        if linked_theme_directory_created {
            assert!(
                fs::symlink_metadata(linked_theme_directory)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        assert!(
            fs::symlink_metadata(style_file_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::symlink_metadata(theme_file_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    fn create_directory_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn create_directory_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_dir(target, link)
    }

    #[test]
    fn rename_preview_is_snapshot_bound_and_does_not_change_vault_bytes() {
        let temp = TempDir::new();
        let index = temp.0.join("Index.md");
        let original = b"\xef\xbb\xbf[[Old|alias]]\r\n";
        fs::write(&index, original).unwrap();
        fs::write(temp.0.join("Old.md"), b"# Old\n").unwrap();

        let vault = VaultRoot::open(&temp.0).unwrap();
        let preview = vault.build_rename_preview("Old.md", "New.md").unwrap();
        assert_eq!(preview.plan.update_count, 1);
        assert_eq!(preview.plan_id.len(), 64);
        vault.verify_rename_preview(&preview).unwrap();
        assert_eq!(fs::read(&index).unwrap(), original);

        fs::write(&index, b"external edit\n").unwrap();
        assert!(matches!(
            vault.verify_rename_preview(&preview),
            Err(super::VaultError::StaleRenamePreview)
        ));
        assert_eq!(fs::read(temp.0.join("Old.md")).unwrap(), b"# Old\n");
    }

    #[test]
    fn symlink_matrix_records_link_and_denies_read_write_traversal() {
        let fixture: Value = serde_json::from_str(SYNC_FAILURE_MATRIX_FIXTURE)
            .expect("vault safety failure-matrix fixture must be valid JSON");
        let scenario = fixture["scenarios"]
            .as_array()
            .expect("failure matrix must contain scenarios")
            .iter()
            .find(|scenario| scenario["id"] == "symlink")
            .expect("failure matrix must contain symlink");
        assert_eq!(
            scenario["expected_outcome"],
            "record-link-and-deny-traversal"
        );
        assert_eq!(
            scenario["applicable_platforms"],
            serde_json::json!(["macOS", "Windows", "Linux"])
        );

        let relative_path_text = scenario["relative_path"].as_str().unwrap();
        let relative_path = PathBuf::from(relative_path_text);
        let symlink_target_text = scenario["symlink_target_utf8"].as_str().unwrap();
        let symlink_target = PathBuf::from(symlink_target_text);
        let temp = TempDir::new();
        let vault_path = temp.0.join("vault");
        let outside_path = temp.0.join("outside.md");
        let outside_bytes = scenario["outside_target_bytes_utf8"]
            .as_str()
            .unwrap()
            .as_bytes();
        let incoming = scenario["incoming_bytes_utf8"].as_str().unwrap().as_bytes();
        let alias_path = vault_path.join(&relative_path);
        fs::create_dir_all(alias_path.parent().unwrap()).unwrap();
        fs::create_dir_all(&vault_path).unwrap();
        fs::write(&outside_path, outside_bytes).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&symlink_target, &alias_path).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&symlink_target, &alias_path).unwrap();

        let app_data_temp = TempDir::new();
        let store = VaultStore::open(&vault_path, &app_data_temp.0).unwrap();
        let snapshot = store.root().snapshot().unwrap();
        let alias = snapshot
            .entries
            .iter()
            .find(|entry| entry.relative_path == relative_path)
            .expect("vault snapshot must record the symlink");
        assert_eq!(scenario["expected_recorded_kind"], "symlink");
        assert_eq!(alias.kind, super::VaultSnapshotEntryKind::Symlink);
        assert_eq!(
            alias
                .symlink_target
                .as_ref()
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/"),
            symlink_target_text
        );
        assert!(matches!(
            store.root().read(&relative_path),
            Err(VaultError::Symlink(_))
        ));
        assert_eq!(scenario["expected_read_error"], "symlink");
        assert!(matches!(
            store.write(VaultWriteRequest {
                relative_path,
                expected_revision_sha256: None,
                bytes: incoming.to_vec(),
            }),
            Err(VaultError::Symlink(_))
        ));
        assert_eq!(scenario["expected_write_error"], "symlink");
        assert_eq!(
            fs::read(&outside_path).unwrap(),
            scenario["expected_target_bytes_utf8"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec()
        );
        assert!(
            fs::symlink_metadata(&alias_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn cloud_placeholder_matrix_does_not_resolve_unknown_uri_as_vault_path() {
        let fixture: Value = serde_json::from_str(SYNC_FAILURE_MATRIX_FIXTURE)
            .expect("vault safety failure-matrix fixture must be valid JSON");
        let scenario = fixture["scenarios"]
            .as_array()
            .expect("failure matrix must contain scenarios")
            .iter()
            .find(|scenario| scenario["id"] == "cloud-placeholder")
            .expect("failure matrix must contain cloud-placeholder");
        assert_eq!(scenario["expected_outcome"], "do-not-follow-unknown-link");
        assert_eq!(
            scenario["applicable_platforms"],
            serde_json::json!(["macOS", "Windows", "Linux"])
        );

        let relative_path_text = scenario["relative_path"].as_str().unwrap();
        let relative_path = PathBuf::from(relative_path_text);
        let markdown = scenario["markdown_bytes_utf8"].as_str().unwrap();
        let cloud_uri = scenario["cloud_uri_utf8"].as_str().unwrap();
        let vault_temp = TempDir::new();
        let note_path = vault_temp.0.join(&relative_path);
        fs::create_dir_all(note_path.parent().unwrap()).unwrap();
        fs::write(&note_path, markdown.as_bytes()).unwrap();

        let vault = VaultRoot::open(&vault_temp.0).unwrap();
        let links = vault.resolve_links_for_note(&relative_path).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].reference.target, cloud_uri);
        assert_eq!(scenario["expected_link_status"], "external");
        assert_eq!(
            links[0].resolution.status,
            super::LinkResolutionStatus::External
        );
        assert!(scenario["expected_local_target_utf8"].is_null());
        assert!(links[0].resolution.target.is_none());
        assert_eq!(scenario["expected_candidate_count"], 0);
        assert!(links[0].resolution.candidates.is_empty());
    }

    #[test]
    fn revision_checked_writes_preserve_previous_bytes_and_journal_the_operation() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let note_path = vault_temp.0.join("note.md");
        let original = b"\xef\xbb\xbfstatus: old\r\n";
        let next = b"\xef\xbb\xbfstatus: new\r\n";
        fs::write(&note_path, original).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let before = store.root().read("note.md").unwrap();

        let result = store
            .write(VaultWriteRequest {
                relative_path: PathBuf::from("note.md"),
                expected_revision_sha256: Some(before.revision_sha256),
                bytes: next.to_vec(),
            })
            .unwrap();

        assert_eq!(fs::read(&note_path).unwrap(), next);
        assert_eq!(result.read.document.as_bytes(), next);
        assert_ne!(result.read.revision_sha256, sha256_hex(original));
        let recovery_dir = app_data_temp.0.join("recovery");
        let recovery_bytes = fs::read_dir(recovery_dir)
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with("-previous.bin")
            })
            .map(|entry| fs::read(entry.path()).unwrap())
            .unwrap();
        assert_eq!(recovery_bytes, original);
        let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
        assert!(journal.contains("\"state\":\"prepared\""));
        assert!(journal.contains("\"state\":\"committed\""));
        assert!(journal.contains(&result.operation_id));
    }

    #[test]
    fn create_only_publishes_new_bytes_and_journals_the_operation() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("Cards/Created.md");
        fs::create_dir(vault_temp.0.join("Cards")).unwrap();
        let incoming = b"# Created from a Canvas card\r\n";
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();

        let result = store
            .create_new(VaultCreateRequest {
                relative_path: relative_path.clone(),
                bytes: incoming.to_vec(),
            })
            .unwrap();

        assert_eq!(
            fs::read(vault_temp.0.join(&relative_path)).unwrap(),
            incoming
        );
        assert_eq!(result.read.document.as_bytes(), incoming);
        assert_eq!(result.read.revision_sha256, sha256_hex(incoming));
        assert_eq!(
            fs::read(
                app_data_temp
                    .0
                    .join("recovery")
                    .join(format!("{}-incoming.bin", result.operation_id))
            )
            .unwrap(),
            incoming
        );

        let journal = journal_entries(&app_data_temp.0);
        assert_eq!(journal.len(), 2);
        assert_eq!(journal[0]["operation"], "create");
        assert_eq!(journal[0]["state"], "prepared");
        assert_eq!(journal[1]["operation"], "create");
        assert_eq!(journal[1]["state"], "committed");
        assert!(
            journal
                .iter()
                .all(|entry| entry["id"].as_str() == Some(result.operation_id.as_str()))
        );
        assert_eq!(journal[0]["relative_path"], "Cards/Created.md");
        assert_eq!(journal[0]["expected_revision"], Value::Null);
        assert_eq!(journal[0]["next_revision"], sha256_hex(incoming));
    }

    #[test]
    fn create_only_preserves_an_existing_target_and_records_a_conflict() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("Existing.md");
        let target = vault_temp.0.join(&relative_path);
        let current = b"keep this existing note\n";
        let incoming = b"do not replace the note\n";
        fs::write(&target, current).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();

        let preserved_path = match store
            .create_new(VaultCreateRequest {
                relative_path: relative_path.clone(),
                bytes: incoming.to_vec(),
            })
            .unwrap_err()
        {
            VaultError::CreateDestinationExists {
                relative_path: error_path,
                preserved_path,
            } => {
                assert_eq!(error_path, relative_path);
                preserved_path
            }
            error => panic!("existing create target returned the wrong error: {error}"),
        };

        assert_eq!(fs::read(&target).unwrap(), current);
        assert_eq!(fs::read(preserved_path).unwrap(), incoming);
        let journal = journal_entries(&app_data_temp.0);
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0]["operation"], "create");
        assert_eq!(journal[0]["state"], "conflict");
        assert_eq!(journal[0]["relative_path"], "Existing.md");
    }

    #[test]
    fn create_only_preserves_a_target_that_races_in_before_publication() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("Racing.md");
        let target = vault_temp.0.join(&relative_path);
        let racing_bytes = b"created by another writer\n";
        let incoming = b"our requested note\n";
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store.create_race_bytes = Some(racing_bytes.to_vec());

        let preserved_path = match store
            .create_new(VaultCreateRequest {
                relative_path: relative_path.clone(),
                bytes: incoming.to_vec(),
            })
            .unwrap_err()
        {
            VaultError::CreateDestinationExists {
                relative_path: error_path,
                preserved_path,
            } => {
                assert_eq!(error_path, relative_path);
                preserved_path
            }
            error => panic!("racing create target returned the wrong error: {error}"),
        };

        assert_eq!(fs::read(&target).unwrap(), racing_bytes);
        assert_eq!(fs::read(preserved_path).unwrap(), incoming);
        let journal = journal_entries(&app_data_temp.0);
        assert_eq!(
            journal
                .iter()
                .map(|entry| entry["state"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["prepared", "conflict"]
        );
        assert!(journal.iter().all(|entry| entry["operation"] == "create"));
    }

    #[test]
    fn failed_create_publication_preserves_incoming_bytes_for_recovery() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("Unsupported.md");
        let target = vault_temp.0.join(&relative_path);
        let incoming = b"incoming bytes survive failed publication\n";
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store.fail_create_link = true;

        let error = store
            .create_new(VaultCreateRequest {
                relative_path: relative_path.clone(),
                bytes: incoming.to_vec(),
            })
            .unwrap_err();
        assert!(matches!(
            error,
            VaultError::WriteFailed {
                relative_path: error_path,
                ..
            } if error_path == relative_path
        ));

        assert!(!target.exists());
        let journal = journal_entries(&app_data_temp.0);
        assert_eq!(
            journal
                .iter()
                .map(|entry| entry["state"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["prepared", "failed"]
        );
        let operation_id = journal[0]["id"].as_str().unwrap();
        assert_eq!(journal[0]["operation"], "create");
        assert_eq!(
            fs::read(
                app_data_temp
                    .0
                    .join("recovery")
                    .join(format!("{operation_id}-incoming.bin"))
            )
            .unwrap(),
            incoming
        );
    }

    #[test]
    fn recovery_publishes_a_prepared_create_that_was_not_yet_published() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("Recovered/Created.md");
        let target = vault_temp.0.join(&relative_path);
        let relative_path_text = "Recovered/Created.md";
        let operation_id = "prepared-create-recovery";
        let incoming = b"prepared incoming bytes\n";
        let revision = sha256_hex(incoming);
        fs::create_dir(vault_temp.0.join("Recovered")).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store
            .preserve_bytes(
                "recovery",
                &format!("{operation_id}-incoming"),
                ".bin",
                relative_path_text,
                incoming,
                &revision,
                None,
                None,
            )
            .unwrap();
        store
            .append_create_journal(
                operation_id,
                "prepared",
                relative_path_text,
                None,
                &revision,
                None,
            )
            .unwrap();
        let pending_history = store
            .history_records()
            .unwrap()
            .into_iter()
            .filter(|record| record.id.starts_with(operation_id))
            .collect::<Vec<_>>();
        assert!(!pending_history.is_empty());
        assert!(pending_history.iter().all(|record| record.protected));
        assert!(!target.exists());
        drop(store);

        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let report = store.recover_pending_writes().unwrap();

        assert_eq!(report.recovered_operations, vec![operation_id]);
        assert!(report.needs_attention.is_empty());
        assert_eq!(fs::read(&target).unwrap(), incoming);
        let recovered_history = store
            .history_records()
            .unwrap()
            .into_iter()
            .filter(|record| record.id.starts_with(operation_id))
            .collect::<Vec<_>>();
        assert!(!recovered_history.is_empty());
        assert!(recovered_history.iter().all(|record| !record.protected));
        let journal = journal_entries(&app_data_temp.0);
        assert_eq!(
            journal
                .iter()
                .map(|entry| entry["state"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["prepared", "committed"]
        );
        assert!(
            journal
                .iter()
                .all(|entry| entry["id"].as_str() == Some(operation_id))
        );
    }

    #[test]
    fn recovery_finishes_a_create_published_before_its_commit_record() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("Published.md");
        let target = vault_temp.0.join(&relative_path);
        let incoming = b"published before commit journaling\n";
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store.fail_create_committed_journal = true;

        assert!(matches!(
            store.create_new(VaultCreateRequest {
                relative_path: relative_path.clone(),
                bytes: incoming.to_vec(),
            }),
            Err(VaultError::RecoveryRequired { relative_path: error_path, .. })
                if error_path == relative_path
        ));
        assert_eq!(fs::read(&target).unwrap(), incoming);
        let journal_before_recovery = journal_entries(&app_data_temp.0);
        assert_eq!(
            journal_before_recovery
                .iter()
                .map(|entry| entry["state"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["prepared", "recovery_required"]
        );
        let operation_id = journal_before_recovery[0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        drop(store);

        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let report = store.recover_pending_writes().unwrap();

        assert_eq!(report.recovered_operations, vec![operation_id]);
        assert!(report.needs_attention.is_empty());
        assert_eq!(fs::read(&target).unwrap(), incoming);
        let journal = journal_entries(&app_data_temp.0);
        assert_eq!(
            journal
                .iter()
                .map(|entry| entry["state"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["prepared", "recovery_required", "committed"]
        );
    }

    #[test]
    fn create_only_rejects_a_missing_parent_without_creating_directories() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let missing_parent = vault_temp.0.join("Missing");
        let target = missing_parent.join("Created.md");
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();

        assert!(
            store
                .create_new(VaultCreateRequest {
                    relative_path: PathBuf::from("Missing/Created.md"),
                    bytes: b"do not create the parent\n".to_vec(),
                })
                .is_err()
        );

        assert!(!missing_parent.exists());
        assert!(!target.exists());
        assert!(!app_data_temp.0.join("recovery").exists());
        assert!(!app_data_temp.0.join("journal.jsonl").exists());
    }

    #[test]
    fn create_only_rejects_a_symlinked_parent_without_writing_outside_the_vault() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let external_temp = TempDir::new();
        let outside_target = external_temp.0.join("Created.md");
        let linked_parent = vault_temp.0.join("Linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&external_temp.0, &linked_parent).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&external_temp.0, &linked_parent).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();

        assert!(
            store
                .create_new(VaultCreateRequest {
                    relative_path: PathBuf::from("Linked/Created.md"),
                    bytes: b"must stay within the selected vault\n".to_vec(),
                })
                .is_err()
        );

        assert!(!outside_target.exists());
        assert!(!app_data_temp.0.join("recovery").exists());
        assert!(!app_data_temp.0.join("journal.jsonl").exists());
    }

    #[test]
    fn recovery_converts_an_interrupted_create_interloper_into_a_resolvable_conflict() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("Interloper.md");
        let target = vault_temp.0.join(&relative_path);
        let relative_path_text = "Interloper.md";
        let operation_id = "interrupted-create-interloper";
        let incoming = b"preserve requested note\n";
        let current = b"preserve the interloper\n";
        let revision = sha256_hex(incoming);
        fs::write(&target, current).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store
            .preserve_bytes(
                "recovery",
                &format!("{operation_id}-incoming"),
                ".bin",
                relative_path_text,
                incoming,
                &revision,
                None,
                None,
            )
            .unwrap();
        store
            .append_create_journal(
                operation_id,
                "prepared",
                relative_path_text,
                None,
                &revision,
                None,
            )
            .unwrap();
        drop(store);

        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let report = store.recover_pending_writes().unwrap();

        assert!(report.recovered_operations.is_empty());
        assert_eq!(report.needs_attention.len(), 1);
        assert_eq!(report.needs_attention[0].operation_id, operation_id);
        assert_eq!(fs::read(&target).unwrap(), current);
        let conflict = store
            .read_conflict(&format!("{operation_id}-incoming"), &relative_path)
            .unwrap();
        assert_eq!(conflict.bytes.as_slice(), incoming);
        let current_revision = sha256_hex(current);
        assert_eq!(
            conflict.record.current_revision_sha256.as_deref(),
            Some(current_revision.as_str())
        );
        let journal = journal_entries(&app_data_temp.0);
        assert_eq!(
            journal
                .iter()
                .map(|entry| entry["state"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["prepared", "conflict"]
        );
    }

    #[test]
    fn recovery_cleans_a_staging_link_left_after_create_commit() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("Cleanup.md");
        let target = vault_temp.0.join(&relative_path);
        let incoming = b"published with a leftover staging link\n";
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store.fail_create_temporary_cleanup = true;

        store
            .create_new(VaultCreateRequest {
                relative_path: relative_path.clone(),
                bytes: incoming.to_vec(),
            })
            .unwrap();
        let journal_before_recovery = journal_entries(&app_data_temp.0);
        let operation_id = journal_before_recovery[0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let temporary_path = vault_temp.0.join(create_temporary_name(&operation_id));
        assert!(temporary_path.exists());
        assert_eq!(fs::read(&target).unwrap(), incoming);
        drop(store);

        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let report = store.recover_pending_writes().unwrap();

        assert!(report.recovered_operations.is_empty());
        assert!(report.needs_attention.is_empty());
        assert!(!temporary_path.exists());
        assert_eq!(fs::read(&target).unwrap(), incoming);
        let journal_after_recovery = journal_entries(&app_data_temp.0);
        assert_eq!(
            journal_after_recovery
                .iter()
                .map(|entry| entry["state"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["prepared", "committed"]
        );
        assert_eq!(journal_after_recovery[0]["id"], operation_id);
    }

    #[test]
    fn interrupted_create_with_an_identical_interloper_is_still_a_conflict() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("IdenticalInterloper.md");
        let target = vault_temp.0.join(&relative_path);
        let relative_path_text = "IdenticalInterloper.md";
        let operation_id = "identical-create-interloper";
        let incoming = b"same bytes from another writer\n";
        let revision = sha256_hex(incoming);
        fs::write(&target, incoming).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store
            .preserve_bytes(
                "recovery",
                &format!("{operation_id}-incoming"),
                ".bin",
                relative_path_text,
                incoming,
                &revision,
                None,
                None,
            )
            .unwrap();
        store
            .append_create_journal(
                operation_id,
                "prepared",
                relative_path_text,
                None,
                &revision,
                None,
            )
            .unwrap();
        drop(store);

        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let report = store.recover_pending_writes().unwrap();

        assert!(report.recovered_operations.is_empty());
        assert_eq!(report.needs_attention.len(), 1);
        assert_eq!(report.needs_attention[0].operation_id, operation_id);
        assert_eq!(fs::read(&target).unwrap(), incoming);
        let conflict = store
            .read_conflict(&format!("{operation_id}-incoming"), &relative_path)
            .unwrap();
        assert_eq!(conflict.bytes.as_slice(), incoming);
        assert_eq!(
            conflict.record.current_revision_sha256.as_deref(),
            Some(revision.as_str())
        );
        let journal = journal_entries(&app_data_temp.0);
        assert_eq!(
            journal
                .iter()
                .map(|entry| entry["state"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["prepared", "conflict"]
        );
    }

    #[test]
    fn recovery_preserves_an_ambiguous_partial_create_staging_file() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("Partial.md");
        let target = vault_temp.0.join(&relative_path);
        let operation_id = "partial-create-stage";
        let incoming = b"complete bytes survive a partial stage\n";
        let revision = sha256_hex(incoming);
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store
            .preserve_bytes(
                "recovery",
                &format!("{operation_id}-incoming"),
                ".bin",
                "Partial.md",
                incoming,
                &revision,
                None,
                None,
            )
            .unwrap();
        store
            .append_create_journal(
                operation_id,
                "prepared",
                "Partial.md",
                None,
                &revision,
                None,
            )
            .unwrap();
        let temporary_path = vault_temp.0.join(create_temporary_name(operation_id));
        fs::write(&temporary_path, &incoming[..8]).unwrap();
        drop(store);

        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let report = store.recover_pending_writes().unwrap();

        assert!(report.recovered_operations.is_empty());
        assert_eq!(report.needs_attention.len(), 1);
        assert_eq!(report.needs_attention[0].operation_id, operation_id);
        assert!(!target.exists());
        assert_eq!(fs::read(&temporary_path).unwrap(), &incoming[..8]);
        assert_eq!(
            fs::read(
                app_data_temp
                    .0
                    .join("recovery")
                    .join(format!("{operation_id}-incoming.bin"))
            )
            .unwrap(),
            incoming
        );
    }

    #[test]
    fn terminal_recovery_preserves_a_foreign_exact_revision_stage_file() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("ForeignStage.md");
        let incoming = b"same bytes, separate file identity\n";
        let revision = sha256_hex(incoming);
        let operation_id = "foreign-exact-stage";
        let target = vault_temp.0.join(&relative_path);
        let temporary_path = vault_temp.0.join(create_temporary_name(operation_id));
        fs::write(&target, incoming).unwrap();
        fs::write(&temporary_path, incoming).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store
            .append_create_journal(
                operation_id,
                "prepared",
                "ForeignStage.md",
                None,
                &revision,
                None,
            )
            .unwrap();
        store
            .append_create_journal(
                operation_id,
                "committed",
                "ForeignStage.md",
                None,
                &revision,
                None,
            )
            .unwrap();
        drop(store);

        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let report = store.recover_pending_writes().unwrap();

        assert!(report.recovered_operations.is_empty());
        assert_eq!(report.needs_attention.len(), 1);
        assert_eq!(report.needs_attention[0].operation_id, operation_id);
        assert_eq!(fs::read(&target).unwrap(), incoming);
        assert_eq!(fs::read(&temporary_path).unwrap(), incoming);
    }

    #[test]
    fn interrupted_create_does_not_adopt_a_foreign_exact_revision_stage_file() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("PreparedForeignStage.md");
        let incoming = b"exact bytes do not prove stage ownership\n";
        let revision = sha256_hex(incoming);
        let operation_id = "prepared-foreign-exact-stage";
        let target = vault_temp.0.join(&relative_path);
        let temporary_path = vault_temp.0.join(create_temporary_name(operation_id));
        fs::write(&temporary_path, incoming).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store
            .preserve_bytes(
                "recovery",
                &format!("{operation_id}-incoming"),
                ".bin",
                "PreparedForeignStage.md",
                incoming,
                &revision,
                None,
                None,
            )
            .unwrap();
        store
            .append_create_journal(
                operation_id,
                "prepared",
                "PreparedForeignStage.md",
                None,
                &revision,
                None,
            )
            .unwrap();
        drop(store);

        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let report = store.recover_pending_writes().unwrap();

        assert!(report.recovered_operations.is_empty());
        assert_eq!(report.needs_attention.len(), 1);
        assert_eq!(report.needs_attention[0].operation_id, operation_id);
        assert!(!target.exists());
        assert_eq!(fs::read(&temporary_path).unwrap(), incoming);
        assert_eq!(
            fs::read(
                app_data_temp
                    .0
                    .join("recovery")
                    .join(format!("{operation_id}-incoming.bin"))
            )
            .unwrap(),
            incoming
        );
    }

    #[test]
    fn interrupted_conflict_does_not_terminalize_while_staging_remains() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("ConflictStage.md");
        let target = vault_temp.0.join(&relative_path);
        let incoming = b"incoming intended note bytes\n";
        let interloper = b"existing note bytes\n";
        let revision = sha256_hex(incoming);
        let operation_id = "conflict-partial-stage";
        let temporary_path = vault_temp.0.join(create_temporary_name(operation_id));
        fs::write(&target, interloper).unwrap();
        fs::write(&temporary_path, &incoming[..7]).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store
            .preserve_bytes(
                "recovery",
                &format!("{operation_id}-incoming"),
                ".bin",
                "ConflictStage.md",
                incoming,
                &revision,
                None,
                None,
            )
            .unwrap();
        store
            .append_create_journal(
                operation_id,
                "prepared",
                "ConflictStage.md",
                None,
                &revision,
                None,
            )
            .unwrap();
        drop(store);

        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let report = store.recover_pending_writes().unwrap();

        assert!(report.recovered_operations.is_empty());
        assert_eq!(report.needs_attention.len(), 1);
        assert_eq!(report.needs_attention[0].operation_id, operation_id);
        assert_eq!(fs::read(&target).unwrap(), interloper);
        assert_eq!(fs::read(&temporary_path).unwrap(), &incoming[..7]);
        let journal = journal_entries(&app_data_temp.0);
        let journal_states = journal
            .iter()
            .map(|entry| entry["state"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(journal_states.first(), Some(&"prepared"));
        assert_eq!(journal_states.last(), Some(&"recovery_required"));
        assert!(
            !journal_states
                .iter()
                .any(|state| { matches!(*state, "committed" | "conflict") })
        );
        assert!(
            store
                .read_conflict(&format!("{operation_id}-incoming"), &relative_path)
                .is_ok()
        );
    }

    #[test]
    fn failed_partial_create_write_cleans_its_staging_file_and_keeps_incoming_bytes() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("WriteFailure.md");
        let target = vault_temp.0.join(&relative_path);
        let incoming = b"the complete incoming note\n";
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store.fail_create_write_after_bytes = Some(7);

        assert!(matches!(
            store.create_new(VaultCreateRequest {
                relative_path: relative_path.clone(),
                bytes: incoming.to_vec(),
            }),
            Err(VaultError::WriteFailed { .. })
        ));

        let journal = journal_entries(&app_data_temp.0);
        let operation_id = journal[0]["id"].as_str().unwrap();
        let temporary_path = vault_temp.0.join(create_temporary_name(operation_id));
        assert!(!target.exists());
        assert!(!temporary_path.exists());
        assert_eq!(
            fs::read(
                app_data_temp
                    .0
                    .join("recovery")
                    .join(format!("{operation_id}-incoming.bin"))
            )
            .unwrap(),
            incoming
        );
        assert_eq!(
            journal
                .iter()
                .map(|entry| entry["state"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["prepared", "failed"]
        );
    }

    #[test]
    fn replaced_create_staging_entry_is_not_published() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let relative_path = PathBuf::from("ReplacedStage.md");
        let target = vault_temp.0.join(&relative_path);
        let incoming = b"the requested note bytes\n";
        let replacement = b"foreign staging contents\n";
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store.replace_create_temporary_before_link = Some(replacement.to_vec());

        assert!(matches!(
            store.create_new(VaultCreateRequest {
                relative_path: relative_path.clone(),
                bytes: incoming.to_vec(),
            }),
            Err(VaultError::RecoveryRequired { .. })
        ));

        let journal = journal_entries(&app_data_temp.0);
        let operation_id = journal[0]["id"].as_str().unwrap();
        let temporary_path = vault_temp.0.join(create_temporary_name(operation_id));
        assert!(!target.exists());
        assert_eq!(fs::read(&temporary_path).unwrap(), replacement);
        assert_eq!(
            fs::read(
                app_data_temp
                    .0
                    .join("recovery")
                    .join(format!("{operation_id}-incoming.bin"))
            )
            .unwrap(),
            incoming
        );
        assert_eq!(journal.last().unwrap()["state"], "recovery_required");
    }

    #[test]
    fn interrupted_write_fixture_recovers_or_preserves_every_version() {
        let atomic_fixture: Value = serde_json::from_str(SYNC_ATOMIC_WRITE_FIXTURE)
            .expect("atomic-write fixture must be valid JSON");
        assert_eq!(atomic_fixture["id"], "fixture:sync-atomic-write");
        assert!(
            atomic_fixture["protocol"]["windows"]
                .as_str()
                .unwrap()
                .contains("not one atomic namespace replacement")
        );
        assert!(
            atomic_fixture["protocol"]["power_loss"]
                .as_str()
                .unwrap()
                .contains("no universal power-loss durability claim")
        );

        let fixture: Value = serde_json::from_str(SYNC_INTERRUPTED_WRITE_FIXTURE)
            .expect("interrupted-write fixture must be valid JSON");
        assert_eq!(fixture["id"], "fixture:sync-interrupted-write");
        for case in fixture["cases"].as_array().expect("fixture cases") {
            if case["platform"].as_str() == Some("windows") && !cfg!(windows) {
                continue;
            }
            let vault_temp = TempDir::new();
            let app_data_temp = TempDir::new();
            let relative_path = PathBuf::from(fixture["relative_path"].as_str().unwrap());
            let target_path = vault_temp.0.join(&relative_path);
            fs::create_dir_all(target_path.parent().unwrap()).unwrap();
            let initial = case["initial_bytes"].as_str().map(str::as_bytes);
            if let Some(initial) = initial {
                fs::write(&target_path, initial).unwrap();
            }
            let incoming = case["incoming_bytes"].as_str().unwrap().as_bytes();
            let target_at_restart = case["target_at_restart"].as_str().map(str::as_bytes);
            let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
            let operation_id = super::next_operation_id();
            let relative_path_text = super::path_to_slashes(&relative_path).unwrap();
            let expected_revision = initial.map(sha256_hex);
            if let Some(previous) = initial {
                store
                    .preserve_bytes(
                        "recovery",
                        &format!("{operation_id}-previous"),
                        ".bin",
                        &relative_path_text,
                        previous,
                        expected_revision.as_deref().unwrap(),
                        expected_revision.as_deref(),
                        expected_revision.as_deref(),
                    )
                    .unwrap();
            }
            let next_revision = sha256_hex(incoming);
            store
                .preserve_bytes(
                    "recovery",
                    &format!("{operation_id}-incoming"),
                    ".bin",
                    &relative_path_text,
                    incoming,
                    &next_revision,
                    expected_revision.as_deref(),
                    expected_revision.as_deref(),
                )
                .unwrap();
            store
                .append_journal(
                    &operation_id,
                    "prepared",
                    &relative_path_text,
                    expected_revision.as_deref(),
                    &next_revision,
                    None,
                )
                .unwrap();
            let pending_history = store
                .history_records()
                .unwrap()
                .into_iter()
                .filter(|record| record.id.starts_with(operation_id.as_str()))
                .collect::<Vec<_>>();
            assert!(!pending_history.is_empty());
            assert!(pending_history.iter().all(|record| record.protected));
            let windows_backup_path = if case["windows_backup_at_restart"] == true {
                let file_name = target_path.file_name().unwrap().to_string_lossy();
                let backup_path = target_path
                    .parent()
                    .unwrap()
                    .join(format!(".{file_name}.{operation_id}.backup"));
                fs::rename(&target_path, &backup_path).unwrap();
                Some(backup_path)
            } else {
                match target_at_restart {
                    Some(bytes) => fs::write(&target_path, bytes).unwrap(),
                    None => {
                        if target_path.exists() {
                            fs::remove_file(&target_path).unwrap();
                        }
                    }
                }
                None
            };
            drop(store);

            let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
            let report = store.recover_pending_writes().unwrap();
            let expected_target = case["expected_target"].as_str().map(str::as_bytes);
            let needs_attention = case["expected_outcome"]
                .as_str()
                .unwrap()
                .contains("recovery-required");
            if needs_attention {
                assert!(report.recovered_operations.is_empty());
                assert_eq!(report.needs_attention.len(), 1);
                assert_eq!(fs::read(&target_path).unwrap(), expected_target.unwrap());
                assert!(
                    report.needs_attention[0]
                        .reason
                        .contains("expected revision")
                );
                assert!(
                    store
                        .history_records()
                        .unwrap()
                        .into_iter()
                        .filter(|record| record.id.starts_with(operation_id.as_str()))
                        .all(|record| record.protected)
                );
                assert_eq!(
                    fs::read(
                        app_data_temp
                            .0
                            .join("recovery")
                            .join(format!("{operation_id}-incoming.bin"))
                    )
                    .unwrap(),
                    incoming
                );
                let repeated = store.recover_pending_writes().unwrap();
                assert_eq!(repeated.needs_attention.len(), 1);
                assert_eq!(fs::read(&target_path).unwrap(), expected_target.unwrap());
            } else {
                assert_eq!(report.recovered_operations, vec![operation_id.clone()]);
                assert!(report.needs_attention.is_empty());
                assert_eq!(fs::read(&target_path).unwrap(), expected_target.unwrap());
                assert!(
                    store
                        .history_records()
                        .unwrap()
                        .into_iter()
                        .filter(|record| record.id.starts_with(operation_id.as_str()))
                        .all(|record| !record.protected)
                );
                let repeated = store.recover_pending_writes().unwrap();
                assert_eq!(repeated, super::VaultWriteRecoveryReport::default());
            }
            assert_eq!(
                fs::read(
                    app_data_temp
                        .0
                        .join("recovery")
                        .join(format!("{operation_id}-incoming.bin"))
                )
                .unwrap(),
                incoming
            );
            if let Some(backup_path) = windows_backup_path {
                assert!(!backup_path.exists());
            }
            if let Some(previous) = initial {
                assert_eq!(
                    fs::read(
                        app_data_temp
                            .0
                            .join("recovery")
                            .join(format!("{operation_id}-previous.bin"))
                    )
                    .unwrap(),
                    previous
                );
            }
        }
    }

    #[test]
    fn sync_revision_merge_fixture_merges_safe_edits_and_preserves_conflicts() {
        let fixture: Value = serde_json::from_str(SYNC_REVISION_MERGE_FIXTURE)
            .expect("revision-merge fixture must be valid JSON");
        assert_eq!(fixture["id"], "fixture:sync-revision-merge");
        let relative_path = PathBuf::from(fixture["relative_path"].as_str().unwrap());

        for case in fixture["cases"].as_array().expect("fixture cases") {
            let vault_temp = TempDir::new();
            let app_data_temp = TempDir::new();
            let vault_path = vault_temp.0.join("vault");
            fs::create_dir_all(vault_path.join("Notes")).unwrap();
            let target_path = vault_path.join(&relative_path);
            let base_bytes = case["base_bytes"].as_str().unwrap().as_bytes();
            let incoming_bytes = case["incoming_bytes"].as_str().unwrap().as_bytes();
            fs::write(&target_path, base_bytes).unwrap();
            let store = VaultStore::open(&vault_path, &app_data_temp.0).unwrap();

            if let Some(current_bytes) = case["current_bytes"].as_str() {
                fs::write(&target_path, current_bytes.as_bytes()).unwrap();
            } else {
                fs::remove_file(&target_path).unwrap();
            }

            let result = store
                .merge_write(&relative_path, base_bytes, incoming_bytes)
                .unwrap();
            let status = match result.merge.status {
                MergeStatus::Unchanged => "unchanged",
                MergeStatus::Merged => "merged",
                MergeStatus::Conflict => "conflict",
            };
            assert_eq!(
                status,
                case["expected_status"].as_str().unwrap(),
                "{}",
                case["id"]
            );

            match case["expected_target"].as_str() {
                Some(expected_target) => {
                    assert_eq!(
                        fs::read(&target_path).unwrap(),
                        expected_target.as_bytes(),
                        "{}",
                        case["id"]
                    );
                }
                None => assert!(!target_path.exists(), "{}", case["id"]),
            }

            if status == "conflict" {
                assert!(result.written.is_none(), "{}", case["id"]);
                let preserved_path = result
                    .preserved_incoming_path
                    .as_ref()
                    .expect("conflict bytes must be preserved");
                let expected_incoming = case["expected_preserved_incoming"]
                    .as_str()
                    .unwrap()
                    .as_bytes();
                assert_eq!(fs::read(preserved_path).unwrap(), expected_incoming);

                let conflict = store
                    .history_records()
                    .unwrap()
                    .into_iter()
                    .find(|record| {
                        record.kind == VaultHistoryKind::Conflict
                            && record.relative_path == relative_path
                    })
                    .expect("unresolved merge must have an explicit protected conflict record");
                assert!(conflict.protected);
                let expected_base_revision = sha256_hex(base_bytes);
                assert_eq!(
                    conflict.expected_revision_sha256.as_deref(),
                    Some(expected_base_revision.as_str())
                );
                let expected_current_revision = case["current_bytes"]
                    .as_str()
                    .map(|bytes| sha256_hex(bytes.as_bytes()));
                assert_eq!(conflict.current_revision_sha256, expected_current_revision);
                assert_eq!(
                    store
                        .read_conflict(&conflict.id, &relative_path)
                        .unwrap()
                        .bytes,
                    expected_incoming
                );
                let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
                assert!(journal.contains("\"state\":\"conflict\""), "{}", case["id"]);
            } else {
                assert!(result.preserved_incoming_path.is_none(), "{}", case["id"]);
                assert!(result.written.is_some(), "{}", case["id"]);
                assert!(result.merge.bytes.is_some(), "{}", case["id"]);
            }
        }
    }

    #[test]
    fn concurrent_edit_matrix_preserves_external_target_and_incoming_conflict() {
        let fixture: Value = serde_json::from_str(SYNC_FAILURE_MATRIX_FIXTURE)
            .expect("vault safety failure-matrix fixture must be valid JSON");
        let scenario = fixture["scenarios"]
            .as_array()
            .expect("failure matrix must contain scenarios")
            .iter()
            .find(|scenario| scenario["id"] == "concurrent-edit")
            .expect("failure matrix must contain concurrent-edit");
        assert_eq!(scenario["fault_stage"], "after-base-read-before-write");
        assert_eq!(
            scenario["expected_outcome"],
            "preserve-incoming-as-conflict"
        );
        assert_eq!(
            scenario["applicable_platforms"],
            serde_json::json!(["macOS", "Windows", "Linux"])
        );

        let relative_path_text = scenario["relative_path"].as_str().unwrap();
        let relative_path = PathBuf::from(relative_path_text);
        let initial = scenario["initial_bytes_utf8"].as_str().unwrap().as_bytes();
        let external = scenario["external_bytes_utf8"].as_str().unwrap().as_bytes();
        let incoming = scenario["incoming_bytes_utf8"].as_str().unwrap().as_bytes();
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let target_path = vault_temp.0.join(&relative_path);
        fs::create_dir_all(target_path.parent().unwrap()).unwrap();
        fs::write(&target_path, initial).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let stale = store.root().read(&relative_path).unwrap();
        let expected_revision = sha256_hex(initial);
        let current_revision = sha256_hex(external);
        assert_eq!(stale.revision_sha256, expected_revision);
        fs::write(&target_path, external).unwrap();

        let (conflict_path, recorded_expected, recorded_current, preserved_path) = match store
            .write(VaultWriteRequest {
                relative_path: relative_path.clone(),
                expected_revision_sha256: Some(stale.revision_sha256),
                bytes: incoming.to_vec(),
            }) {
            Err(VaultError::RevisionConflict {
                relative_path,
                expected_revision,
                current_revision,
                preserved_path,
            }) => (
                relative_path,
                expected_revision,
                current_revision,
                preserved_path,
            ),
            Err(error) => panic!("stale concurrent edit returned the wrong error: {error}"),
            Ok(_) => panic!("stale concurrent edit replaced the external target"),
        };

        assert_eq!(conflict_path, relative_path);
        assert_eq!(
            recorded_expected.as_deref(),
            Some(expected_revision.as_str())
        );
        assert_eq!(recorded_current.as_deref(), Some(current_revision.as_str()));
        assert_eq!(
            fs::read(&target_path).unwrap(),
            scenario["expected_target_bytes_utf8"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec()
        );
        assert_eq!(
            fs::read(&preserved_path).unwrap(),
            scenario["expected_conflict_bytes_utf8"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec()
        );

        let conflict = store
            .history_records()
            .unwrap()
            .into_iter()
            .find(|record| {
                record.kind == VaultHistoryKind::Conflict && record.relative_path == relative_path
            })
            .expect("concurrent edit must create a protected conflict record");
        assert_eq!(
            conflict.protected,
            scenario["expected_conflict_protected"].as_bool().unwrap()
        );
        assert_eq!(
            conflict.expected_revision_sha256.as_deref(),
            Some(expected_revision.as_str())
        );
        assert_eq!(
            conflict.current_revision_sha256.as_deref(),
            Some(current_revision.as_str())
        );
        let conflict_read = store
            .read_conflict(&conflict.id, &relative_path)
            .expect("conflict history must remain readable");
        assert_eq!(
            conflict_read.bytes,
            scenario["expected_conflict_bytes_utf8"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec()
        );

        let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
        let entries = journal
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()
            .expect("conflict journal must contain valid JSON");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["operation"], "write");
        assert_eq!(entries[0]["state"], scenario["expected_journal_state"]);
        assert_eq!(
            entries[0]["relative_path"].as_str(),
            Some(relative_path_text)
        );
        assert_eq!(
            entries[0]["expected_revision"].as_str(),
            Some(expected_revision.as_str())
        );
        let incoming_revision = sha256_hex(incoming);
        assert_eq!(
            entries[0]["next_revision"].as_str(),
            Some(incoming_revision.as_str())
        );
    }

    #[test]
    fn delete_edit_matrix_preserves_incoming_conflict_without_resurrection() {
        let fixture: Value = serde_json::from_str(SYNC_FAILURE_MATRIX_FIXTURE)
            .expect("vault safety failure-matrix fixture must be valid JSON");
        let scenario = fixture["scenarios"]
            .as_array()
            .expect("failure matrix must contain scenarios")
            .iter()
            .find(|scenario| scenario["id"] == "delete-versus-edit")
            .expect("failure matrix must contain delete-versus-edit");
        assert_eq!(scenario["fault_stage"], "after-base-read-before-delete");
        assert_eq!(
            scenario["expected_outcome"],
            "preserve-incoming-as-conflict"
        );
        assert_eq!(
            scenario["applicable_platforms"],
            serde_json::json!(["macOS", "Windows", "Linux"])
        );

        let relative_path_text = scenario["relative_path"].as_str().unwrap();
        let relative_path = PathBuf::from(relative_path_text);
        let initial = scenario["initial_bytes_utf8"].as_str().unwrap().as_bytes();
        let incoming = scenario["incoming_bytes_utf8"].as_str().unwrap().as_bytes();
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let target_path = vault_temp.0.join(&relative_path);
        fs::create_dir_all(target_path.parent().unwrap()).unwrap();
        fs::write(&target_path, initial).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let stale = store.root().read(&relative_path).unwrap();
        let expected_revision = sha256_hex(initial);
        assert_eq!(stale.revision_sha256, expected_revision);
        fs::remove_file(&target_path).unwrap();

        let (conflict_path, recorded_expected, recorded_current, preserved_path) = match store
            .write(VaultWriteRequest {
                relative_path: relative_path.clone(),
                expected_revision_sha256: Some(stale.revision_sha256),
                bytes: incoming.to_vec(),
            }) {
            Err(VaultError::RevisionConflict {
                relative_path,
                expected_revision,
                current_revision,
                preserved_path,
            }) => (
                relative_path,
                expected_revision,
                current_revision,
                preserved_path,
            ),
            Err(error) => panic!("delete-versus-edit returned the wrong error: {error}"),
            Ok(_) => panic!("stale edit resurrected the deleted target"),
        };

        assert_eq!(conflict_path, relative_path);
        assert_eq!(
            recorded_expected.as_deref(),
            Some(expected_revision.as_str())
        );
        assert!(recorded_current.is_none());
        assert!(scenario["expected_target_bytes_utf8"].is_null());
        assert!(!target_path.exists());
        assert_eq!(
            fs::read(&preserved_path).unwrap(),
            scenario["expected_conflict_bytes_utf8"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec()
        );

        let conflict = store
            .history_records()
            .unwrap()
            .into_iter()
            .find(|record| {
                record.kind == VaultHistoryKind::Conflict && record.relative_path == relative_path
            })
            .expect("delete-versus-edit must create a protected conflict record");
        assert_eq!(
            conflict.protected,
            scenario["expected_conflict_protected"].as_bool().unwrap()
        );
        assert_eq!(
            conflict.expected_revision_sha256.as_deref(),
            Some(expected_revision.as_str())
        );
        assert!(conflict.current_revision_sha256.is_none());
        let conflict_read = store
            .read_conflict(&conflict.id, &relative_path)
            .expect("deleted-note edit must remain readable as a conflict");
        assert_eq!(
            conflict_read.bytes,
            scenario["expected_conflict_bytes_utf8"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec()
        );

        let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
        let entries = journal
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()
            .expect("delete-versus-edit journal must contain valid JSON");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["operation"], "write");
        assert_eq!(entries[0]["state"], scenario["expected_journal_state"]);
        assert_eq!(
            entries[0]["relative_path"].as_str(),
            Some(relative_path_text)
        );
        assert_eq!(
            entries[0]["expected_revision"].as_str(),
            Some(expected_revision.as_str())
        );
        let incoming_revision = sha256_hex(incoming);
        assert_eq!(
            entries[0]["next_revision"].as_str(),
            Some(incoming_revision.as_str())
        );
    }

    #[test]
    fn rename_edit_matrix_preserves_external_move_and_incoming_conflict() {
        let fixture: Value = serde_json::from_str(SYNC_FAILURE_MATRIX_FIXTURE)
            .expect("vault safety failure-matrix fixture must be valid JSON");
        let scenario = fixture["scenarios"]
            .as_array()
            .expect("failure matrix must contain scenarios")
            .iter()
            .find(|scenario| scenario["id"] == "rename-versus-edit")
            .expect("failure matrix must contain rename-versus-edit");
        assert_eq!(
            scenario["fault_stage"],
            "after-base-read-before-external-rename"
        );
        assert_eq!(
            scenario["expected_outcome"],
            "preserve-incoming-as-conflict"
        );
        assert_eq!(
            scenario["applicable_platforms"],
            serde_json::json!(["macOS", "Windows", "Linux"])
        );

        let relative_path_text = scenario["relative_path"].as_str().unwrap();
        let relative_path = PathBuf::from(relative_path_text);
        let renamed_path = PathBuf::from(scenario["renamed_path"].as_str().unwrap());
        let initial = scenario["initial_bytes_utf8"].as_str().unwrap().as_bytes();
        let incoming = scenario["incoming_bytes_utf8"].as_str().unwrap().as_bytes();
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let target_path = vault_temp.0.join(&relative_path);
        let renamed_target_path = vault_temp.0.join(&renamed_path);
        fs::create_dir_all(target_path.parent().unwrap()).unwrap();
        fs::create_dir_all(renamed_target_path.parent().unwrap()).unwrap();
        fs::write(&target_path, initial).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let stale = store.root().read(&relative_path).unwrap();
        let expected_revision = sha256_hex(initial);
        assert_eq!(stale.revision_sha256, expected_revision);
        fs::rename(&target_path, &renamed_target_path).unwrap();

        let (conflict_path, recorded_expected, recorded_current, preserved_path) = match store
            .write(VaultWriteRequest {
                relative_path: relative_path.clone(),
                expected_revision_sha256: Some(stale.revision_sha256),
                bytes: incoming.to_vec(),
            }) {
            Err(VaultError::RevisionConflict {
                relative_path,
                expected_revision,
                current_revision,
                preserved_path,
            }) => (
                relative_path,
                expected_revision,
                current_revision,
                preserved_path,
            ),
            Err(error) => panic!("rename-versus-edit returned the wrong error: {error}"),
            Ok(_) => panic!("stale edit recreated the pre-rename path"),
        };

        assert_eq!(conflict_path, relative_path);
        assert_eq!(
            recorded_expected.as_deref(),
            Some(expected_revision.as_str())
        );
        assert!(recorded_current.is_none());
        assert!(scenario["expected_target_bytes_utf8"].is_null());
        assert!(!target_path.exists());
        assert_eq!(
            fs::read(&renamed_target_path).unwrap(),
            scenario["expected_renamed_path_bytes_utf8"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec()
        );
        assert_eq!(
            fs::read(&preserved_path).unwrap(),
            scenario["expected_conflict_bytes_utf8"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec()
        );

        let conflict = store
            .history_records()
            .unwrap()
            .into_iter()
            .find(|record| {
                record.kind == VaultHistoryKind::Conflict && record.relative_path == relative_path
            })
            .expect("rename-versus-edit must create a protected conflict record");
        assert_eq!(
            conflict.protected,
            scenario["expected_conflict_protected"].as_bool().unwrap()
        );
        assert_eq!(
            conflict.expected_revision_sha256.as_deref(),
            Some(expected_revision.as_str())
        );
        assert!(conflict.current_revision_sha256.is_none());
        let conflict_read = store
            .read_conflict(&conflict.id, &relative_path)
            .expect("renamed-note edit must remain readable as a conflict");
        assert_eq!(
            conflict_read.bytes,
            scenario["expected_conflict_bytes_utf8"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec()
        );

        let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
        let entries = journal
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()
            .expect("rename-versus-edit journal must contain valid JSON");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["operation"], "write");
        assert_eq!(entries[0]["state"], scenario["expected_journal_state"]);
        assert_eq!(
            entries[0]["relative_path"].as_str(),
            Some(relative_path_text)
        );
        assert_eq!(
            entries[0]["expected_revision"].as_str(),
            Some(expected_revision.as_str())
        );
        let incoming_revision = sha256_hex(incoming);
        assert_eq!(
            entries[0]["next_revision"].as_str(),
            Some(incoming_revision.as_str())
        );
    }

    #[test]
    fn failure_matrix_preserves_all_versions_for_disk_full_and_permission_loss() {
        let fixture: Value = serde_json::from_str(SYNC_FAILURE_MATRIX_FIXTURE)
            .expect("vault safety failure-matrix fixture must be valid JSON");
        assert_eq!(fixture["schema_version"], 1);
        assert_eq!(fixture["id"], "fixture:sync-failure-matrix");
        let scenarios = fixture["scenarios"]
            .as_array()
            .expect("failure matrix must contain scenarios");

        for scenario_id in ["disk-full", "permission-loss"] {
            let scenario = scenarios
                .iter()
                .find(|scenario| scenario["id"] == scenario_id)
                .unwrap_or_else(|| panic!("failure matrix is missing {scenario_id}"));
            assert_eq!(
                scenario["expected_outcome"], "preserve-incoming-as-failed-history",
                "{scenario_id}"
            );
            assert_eq!(
                scenario["applicable_platforms"],
                serde_json::json!(["macOS", "Windows", "Linux"]),
                "{scenario_id}"
            );
            let initial = scenario["initial_bytes_utf8"]
                .as_str()
                .expect("scenario must include initial source bytes")
                .as_bytes();
            let incoming = scenario["incoming_bytes_utf8"]
                .as_str()
                .expect("scenario must include incoming source bytes")
                .as_bytes();
            let vault_temp = TempDir::new();
            let app_data_temp = TempDir::new();
            let note_path = vault_temp.0.join("note.md");
            fs::write(&note_path, initial).unwrap();
            let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
            match scenario["fault_stage"].as_str() {
                Some("before-temp-write") => store.fail_before_temp_write = true,
                Some("before-replace") => store.fail_before_replace = true,
                stage => panic!("unexpected {scenario_id} fault stage: {stage:?}"),
            }
            let expected_revision = store.root().read("note.md").unwrap().revision_sha256;

            let error = store
                .write(VaultWriteRequest {
                    relative_path: PathBuf::from("note.md"),
                    expected_revision_sha256: Some(expected_revision),
                    bytes: incoming.to_vec(),
                })
                .unwrap_err();

            let injected_error = scenario["injected_error"]
                .as_str()
                .expect("scenario must state its injected error");
            assert!(error.to_string().contains(injected_error), "{scenario_id}");
            assert_eq!(
                fs::read(&note_path).unwrap(),
                scenario["expected_target_bytes_utf8"]
                    .as_str()
                    .unwrap()
                    .as_bytes()
                    .to_vec(),
                "{scenario_id}: target bytes"
            );
            assert_eq!(
                history_artifact_bytes(&app_data_temp.0.join("failed"), ".bin"),
                scenario["expected_failed_history_bytes_utf8"]
                    .as_str()
                    .unwrap()
                    .as_bytes()
                    .to_vec(),
                "{scenario_id}: failed-write history"
            );
            let recovery_dir = app_data_temp.0.join("recovery");
            assert_eq!(
                history_artifact_bytes(&recovery_dir, "-previous.bin"),
                scenario["expected_previous_recovery_bytes_utf8"]
                    .as_str()
                    .unwrap()
                    .as_bytes()
                    .to_vec(),
                "{scenario_id}: previous recovery image"
            );
            assert_eq!(
                history_artifact_bytes(&recovery_dir, "-incoming.bin"),
                scenario["expected_incoming_recovery_bytes_utf8"]
                    .as_str()
                    .unwrap()
                    .as_bytes()
                    .to_vec(),
                "{scenario_id}: incoming recovery image"
            );
            assert!(
                !fs::read_dir(&vault_temp.0)
                    .unwrap()
                    .map(Result::unwrap)
                    .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp")),
                "{scenario_id}: temporary target was left behind"
            );
            let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
            let entries = journal
                .lines()
                .map(serde_json::from_str::<Value>)
                .collect::<Result<Vec<_>, _>>()
                .expect("write journal must contain valid JSON records");
            assert_eq!(entries.len(), 2, "{scenario_id}: journal entry count");
            assert_eq!(entries[0]["state"], "prepared", "{scenario_id}");
            assert_eq!(entries[1]["state"], "failed", "{scenario_id}");
            assert!(
                entries[1]["error"]
                    .as_str()
                    .is_some_and(|message| message.contains(injected_error)),
                "{scenario_id}: journal must retain the failure reason"
            );
        }
    }

    #[test]
    fn partial_sync_matrix_journals_partial_application_and_preserves_each_version() {
        let fixture: Value = serde_json::from_str(SYNC_FAILURE_MATRIX_FIXTURE)
            .expect("vault safety failure-matrix fixture must be valid JSON");
        let scenario = fixture["scenarios"]
            .as_array()
            .expect("failure matrix must contain scenarios")
            .iter()
            .find(|scenario| scenario["id"] == "partial-sync")
            .expect("failure matrix must contain partial-sync");
        assert_eq!(
            scenario["expected_outcome"],
            "journal-batch-and-preserve-failed-version"
        );
        assert_eq!(scenario["fault_stage"], "before-replace");
        assert_eq!(
            scenario["applicable_platforms"],
            serde_json::json!(["macOS", "Windows", "Linux"])
        );

        let files = scenario["files"]
            .as_array()
            .expect("partial-sync must list its batch files");
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        for file in files {
            let relative_path = PathBuf::from(file["relative_path"].as_str().unwrap());
            fs::write(
                vault_temp.0.join(relative_path),
                file["initial_bytes_utf8"].as_str().unwrap().as_bytes(),
            )
            .unwrap();
        }

        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let fault_path = PathBuf::from(scenario["fault_path"].as_str().unwrap());
        store.fail_replace_path = Some(fault_path.clone());
        let requests = files
            .iter()
            .map(|file| {
                let relative_path = PathBuf::from(file["relative_path"].as_str().unwrap());
                let expected_revision = store.root().read(&relative_path).unwrap().revision_sha256;
                VaultWriteRequest {
                    relative_path,
                    expected_revision_sha256: Some(expected_revision),
                    bytes: file["incoming_bytes_utf8"]
                        .as_str()
                        .unwrap()
                        .as_bytes()
                        .to_vec(),
                }
            })
            .collect();

        let injected_error = scenario["injected_error"].as_str().unwrap();
        let error = store.write_batch(requests).unwrap_err();
        assert!(error.to_string().contains(injected_error));

        for file in files {
            let relative_path = file["relative_path"].as_str().unwrap();
            assert_eq!(
                fs::read(vault_temp.0.join(relative_path)).unwrap(),
                file["expected_target_bytes_utf8"]
                    .as_str()
                    .unwrap()
                    .as_bytes()
                    .to_vec(),
                "{relative_path}: target bytes"
            );
            assert_eq!(
                history_artifact_bytes_for_path(
                    &app_data_temp.0.join("recovery"),
                    "-previous.bin",
                    relative_path,
                ),
                file["expected_previous_recovery_bytes_utf8"]
                    .as_str()
                    .unwrap()
                    .as_bytes()
                    .to_vec(),
                "{relative_path}: previous recovery bytes"
            );
            assert_eq!(
                history_artifact_bytes_for_path(
                    &app_data_temp.0.join("recovery"),
                    "-incoming.bin",
                    relative_path,
                ),
                file["expected_incoming_recovery_bytes_utf8"]
                    .as_str()
                    .unwrap()
                    .as_bytes()
                    .to_vec(),
                "{relative_path}: incoming recovery bytes"
            );
            if let Some(failed_bytes) = file["expected_failed_history_bytes_utf8"].as_str() {
                assert_eq!(
                    history_artifact_bytes_for_path(
                        &app_data_temp.0.join("failed"),
                        ".bin",
                        relative_path,
                    ),
                    failed_bytes.as_bytes(),
                    "{relative_path}: failed history bytes"
                );
            }
        }

        assert!(
            !fs::read_dir(&vault_temp.0)
                .unwrap()
                .map(Result::unwrap)
                .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        );
        let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
        let entries = journal
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()
            .expect("write journal must contain valid JSON records");
        let batch_entries = entries
            .iter()
            .filter(|entry| entry["operation"] == "batch")
            .collect::<Vec<_>>();
        assert_eq!(batch_entries.len(), 2);
        assert_eq!(batch_entries[0]["state"], "prepared");
        assert_eq!(
            batch_entries[0]["paths"],
            serde_json::json!(["note.md", "second.md"])
        );
        assert_eq!(batch_entries[1]["state"], scenario["expected_batch_state"]);
        assert_eq!(batch_entries[1]["paths"], batch_entries[0]["paths"]);
        assert!(
            batch_entries[1]["error"]
                .as_str()
                .unwrap()
                .contains(injected_error)
        );

        let write_entries = entries
            .iter()
            .filter(|entry| entry["operation"] == "write")
            .collect::<Vec<_>>();
        assert_eq!(write_entries.len(), 4);
        for file in files {
            let relative_path = file["relative_path"].as_str().unwrap();
            let states = write_entries
                .iter()
                .filter(|entry| entry["relative_path"] == relative_path)
                .map(|entry| entry["state"].as_str().unwrap())
                .collect::<Vec<_>>();
            let expected_terminal = file["write_outcome"].as_str().unwrap();
            assert_eq!(
                states,
                vec!["prepared", expected_terminal],
                "{relative_path}"
            );
        }
    }

    #[test]
    fn failed_commit_journal_rolls_back_a_new_file() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let note_path = vault_temp.0.join("new.md");
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store.fail_committed_journal = true;

        let error = store
            .write(VaultWriteRequest {
                relative_path: PathBuf::from("new.md"),
                expected_revision_sha256: None,
                bytes: b"new note\n".to_vec(),
            })
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("injected committed journal failure")
        );
        assert!(!note_path.exists());
        let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
        assert!(journal.contains("\"state\":\"prepared\""));
        assert!(journal.contains("\"state\":\"failed\""));
    }

    #[test]
    fn failed_commit_journal_with_failed_rollback_recovers_the_prepared_write() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        let note_path = vault_temp.0.join("note.md");
        let previous = b"previous\r\n";
        let incoming = b"incoming\r\n";
        fs::write(&note_path, previous).unwrap();
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store.fail_committed_journal = true;
        store.fail_rollback_replace = true;
        let expected_revision = store.root().read("note.md").unwrap().revision_sha256;

        let error = store
            .write(VaultWriteRequest {
                relative_path: PathBuf::from("note.md"),
                expected_revision_sha256: Some(expected_revision),
                bytes: incoming.to_vec(),
            })
            .unwrap_err();

        assert!(matches!(error, VaultError::RecoveryRequired { .. }));
        assert_eq!(fs::read(&note_path).unwrap(), incoming);
        let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
        assert!(journal.contains("\"state\":\"recovery_required\""));
        let operation_id = journal
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|record| record["state"] == "recovery_required")
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        drop(store);

        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let report = store.recover_pending_writes().unwrap();

        assert_eq!(report.recovered_operations, vec![operation_id]);
        assert!(report.needs_attention.is_empty());
        assert_eq!(fs::read(note_path).unwrap(), incoming);
    }

    #[test]
    fn rename_transaction_moves_source_and_updates_only_planned_targets() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        fs::create_dir(vault_temp.0.join("Archive")).unwrap();
        let index_path = vault_temp.0.join("Index.md");
        let old_path = vault_temp.0.join("Old.md");
        let index = "\u{feff}🌱 [[Old|alias]] [Old](Old.md#Section) ![[Old#^block]]\r\n".as_bytes();
        let original = b"# Section\n\nOpening paragraph ^block\n\n[[Old#Section]]\n";
        fs::write(&index_path, index).unwrap();
        fs::write(&old_path, original).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let preview = store
            .root()
            .build_rename_preview("Old.md", "Archive/New.md")
            .unwrap();

        let result = store.apply_rename_preview(&preview).unwrap();

        let new_path = vault_temp.0.join("Archive").join("New.md");
        assert!(!old_path.exists());
        assert_eq!(
            fs::read(&index_path).unwrap(),
            "\u{feff}🌱 [[Archive/New|alias]] [Old](Archive/New.md#Section) ![[Archive/New#^block]]\r\n"
                .as_bytes()
        );
        assert_eq!(
            fs::read(&new_path).unwrap(),
            b"# Section\n\nOpening paragraph ^block\n\n[[Archive/New#Section]]\n"
        );
        assert_eq!(result.old_path, PathBuf::from("Old.md"));
        assert_eq!(result.new_path, PathBuf::from("Archive/New.md"));
        assert_eq!(result.updated_references, 4);
        assert_eq!(
            result.read.document.as_bytes(),
            fs::read(new_path).unwrap().as_slice()
        );
        let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
        assert!(journal.contains("\"operation\":\"rename\",\"state\":\"prepared\""));
        assert!(journal.contains("\"operation\":\"rename\",\"state\":\"committed\""));
    }

    #[cfg(windows)]
    #[test]
    fn case_only_rename_matrix_preserves_content_revision_and_commits_path_change() {
        let fixture: Value = serde_json::from_str(SYNC_FAILURE_MATRIX_FIXTURE)
            .expect("vault safety failure-matrix fixture must be valid JSON");
        let scenario = fixture["scenarios"]
            .as_array()
            .expect("failure matrix must contain scenarios")
            .iter()
            .find(|scenario| scenario["id"] == "case-only-rename")
            .expect("failure matrix must contain case-only-rename");
        assert_eq!(
            scenario["expected_outcome"],
            "rename-path-case-without-content-rewrite"
        );
        assert_eq!(
            scenario["applicable_platforms"],
            serde_json::json!(["Windows"])
        );
        assert_eq!(scenario["expected_content_write"], false);
        assert_eq!(scenario["expected_content_revision_unchanged"], true);
        assert_eq!(scenario["expected_case_only"], true);

        let old_path_text = scenario["old_relative_path"].as_str().unwrap();
        let new_path_text = scenario["new_relative_path"].as_str().unwrap();
        let old_path = PathBuf::from(old_path_text);
        let new_path = PathBuf::from(new_path_text);
        let initial_bytes = scenario["initial_bytes_utf8"]
            .as_str()
            .unwrap()
            .as_bytes()
            .to_vec();
        let expected_bytes = scenario["expected_content_bytes_utf8"]
            .as_str()
            .unwrap()
            .as_bytes();
        assert_eq!(initial_bytes.as_slice(), expected_bytes);

        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        fs::create_dir_all(vault_temp.0.join(old_path.parent().unwrap())).unwrap();
        fs::write(vault_temp.0.join(&old_path), &initial_bytes).unwrap();
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        // Fail if the transaction tries to replace the moved source with a content write.
        store.fail_replace_path = Some(new_path.clone());
        let before = store.root().read(&old_path).unwrap();
        let before_revision = before.revision_sha256;
        assert_eq!(before_revision, sha256_hex(&initial_bytes));

        let preview = store
            .root()
            .build_rename_preview(&old_path, &new_path)
            .unwrap();
        let result = store.apply_rename_preview(&preview).unwrap();

        assert_eq!(result.old_path, old_path);
        assert_eq!(result.new_path, new_path);
        let after = store.root().read(&new_path).unwrap();
        assert_eq!(after.document.as_bytes(), expected_bytes);
        assert_eq!(after.revision_sha256, before_revision);
        assert_eq!(result.read.document.as_bytes(), expected_bytes);

        let names = fs::read_dir(vault_temp.0.join(new_path.parent().unwrap()))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(names.len(), 1);
        assert_eq!(
            names[0].as_encoded_bytes(),
            new_path.file_name().unwrap().as_encoded_bytes()
        );

        let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
        let records = journal
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()
            .expect("rename journal must contain valid JSON records");
        let committed = records
            .iter()
            .find(|record| record["state"] == scenario["expected_journal_state"])
            .expect("case-only rename must have a committed journal record");
        assert_eq!(committed["old_path"].as_str(), Some(old_path_text));
        assert_eq!(committed["new_path"].as_str(), Some(new_path_text));
        assert_eq!(
            committed["case_only"].as_bool(),
            scenario["expected_case_only"].as_bool()
        );
        assert_eq!(committed["files"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            committed["files"][0]["before_revision"].as_str(),
            Some(before_revision.as_str())
        );
        assert_eq!(
            committed["files"][0]["after_revision"].as_str(),
            Some(before_revision.as_str())
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_reserved_name_matrix_denies_reads_and_writes_without_mutating_vault() {
        let fixture: Value = serde_json::from_str(SYNC_FAILURE_MATRIX_FIXTURE)
            .expect("vault safety failure-matrix fixture must be valid JSON");
        let scenario = fixture["scenarios"]
            .as_array()
            .expect("failure matrix must contain scenarios")
            .iter()
            .find(|scenario| scenario["id"] == "windows-reserved-name")
            .expect("failure matrix must contain windows-reserved-name");
        assert_eq!(scenario["expected_outcome"], "deny-without-mutating-vault");
        assert_eq!(
            scenario["applicable_platforms"],
            serde_json::json!(["Windows"])
        );

        let existing_path = PathBuf::from(scenario["valid_relative_path"].as_str().unwrap());
        let initial_bytes = scenario["initial_bytes_utf8"]
            .as_str()
            .unwrap()
            .as_bytes()
            .to_vec();
        let incoming_bytes = scenario["incoming_bytes_utf8"]
            .as_str()
            .unwrap()
            .as_bytes()
            .to_vec();
        let expected_preserved_bytes = scenario["expected_preserved_version_utf8"]
            .as_str()
            .unwrap()
            .as_bytes();
        assert_eq!(initial_bytes.as_slice(), expected_preserved_bytes);

        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        fs::create_dir_all(vault_temp.0.join(existing_path.parent().unwrap())).unwrap();
        fs::write(vault_temp.0.join(&existing_path), &initial_bytes).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();

        let rejected_paths = scenario["relative_paths_to_reject"]
            .as_array()
            .expect("scenario must list Windows-reserved path forms");
        for rejected_path in rejected_paths {
            let relative_path = PathBuf::from(rejected_path.as_str().unwrap());
            let read_error = store.root().read(&relative_path).unwrap_err();
            assert!(
                read_error
                    .to_string()
                    .contains(scenario["expected_read_error"].as_str().unwrap()),
                "reserved path read returned the wrong error: {read_error}"
            );
            assert!(matches!(read_error, VaultError::WindowsReservedPath(_)));

            let write_error = store
                .write(VaultWriteRequest {
                    relative_path,
                    expected_revision_sha256: None,
                    bytes: incoming_bytes.clone(),
                })
                .unwrap_err();
            assert!(
                write_error
                    .to_string()
                    .contains(scenario["expected_write_error"].as_str().unwrap()),
                "reserved path write returned the wrong error: {write_error}"
            );
            assert!(matches!(write_error, VaultError::WindowsReservedPath(_)));
        }

        assert_eq!(
            fs::read(vault_temp.0.join(&existing_path)).unwrap(),
            expected_preserved_bytes
        );
        let entries = fs::read_dir(vault_temp.0.join(existing_path.parent().unwrap()))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].as_encoded_bytes(),
            existing_path.file_name().unwrap().as_encoded_bytes()
        );
        assert_eq!(scenario["expected_journal_entries"].as_u64(), Some(0));
        assert!(!app_data_temp.0.join("journal.jsonl").exists());
    }

    #[test]
    fn unicode_normalization_matrix_preserves_bytes_across_filesystem_lookup() {
        let fixture: Value = serde_json::from_str(SYNC_FAILURE_MATRIX_FIXTURE)
            .expect("vault safety failure-matrix fixture must be valid JSON");
        let scenario = fixture["scenarios"]
            .as_array()
            .expect("failure matrix must contain scenarios")
            .iter()
            .find(|scenario| scenario["id"] == "unicode-normalization")
            .expect("failure matrix must contain unicode-normalization");
        assert_eq!(scenario["expected_outcome"], "preserve-original-bytes");
        assert_eq!(
            scenario["applicable_platforms"],
            serde_json::json!(["macOS", "Windows", "Linux"])
        );
        assert!(
            scenario["macos_aliases_canonical_path_forms"]
                .as_bool()
                .unwrap()
        );
        assert!(
            scenario["windows_linux_keep_canonical_path_forms_distinct"]
                .as_bool()
                .unwrap()
        );

        let nfc_path_text = scenario["nfc_relative_path"].as_str().unwrap();
        let nfd_path_text = scenario["nfd_relative_path"].as_str().unwrap();
        let nfc_path = PathBuf::from(nfc_path_text);
        let nfd_path = PathBuf::from(nfd_path_text);
        let nfc_bytes = scenario["nfc_bytes_utf8"].as_str().unwrap().as_bytes();
        let nfd_bytes = scenario["nfd_bytes_utf8"].as_str().unwrap().as_bytes();
        assert_ne!(nfc_path, nfd_path);
        assert_ne!(nfc_bytes, nfd_bytes);

        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        fs::create_dir_all(vault_temp.0.join("Notes")).unwrap();

        #[cfg(target_os = "macos")]
        {
            fs::write(vault_temp.0.join(&nfd_path), nfd_bytes).unwrap();
            let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
            for relative_path in [&nfc_path, &nfd_path] {
                let read = store.root().read(relative_path).unwrap();
                assert_eq!(read.document.as_bytes(), nfd_bytes);
                assert_eq!(read.revision_sha256, sha256_hex(nfd_bytes));
            }
            assert_eq!(store.root().snapshot().unwrap().entries.len(), 1);
        }

        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            fs::write(vault_temp.0.join(&nfc_path), nfc_bytes).unwrap();
            fs::write(vault_temp.0.join(&nfd_path), nfd_bytes).unwrap();
            let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
            assert_eq!(
                store.root().read(&nfc_path).unwrap().document.as_bytes(),
                nfc_bytes
            );
            assert_eq!(
                store.root().read(&nfd_path).unwrap().document.as_bytes(),
                nfd_bytes
            );
            let snapshot = store.root().snapshot().unwrap();
            assert_eq!(snapshot.entries.len(), 2);
            let paths = snapshot
                .entries
                .iter()
                .map(|entry| super::path_to_slashes(&entry.relative_path).unwrap())
                .collect::<Vec<_>>();
            assert!(paths.iter().any(|path| path == nfc_path_text));
            assert!(paths.iter().any(|path| path == nfd_path_text));
        }
    }

    #[test]
    fn c03_fixture_failed_apply_restores_prior_reference_write_and_source_move() {
        let fixture: Value = serde_json::from_str(C03_RENAME_FIXTURE)
            .expect("rename-plan fixture must be valid JSON");
        let case = fixture["cases"]
            .as_array()
            .expect("fixture cases must be an array")
            .iter()
            .find(|case| {
                case["id"].as_str() == Some("resolved-wiki-markdown-embed-and-unrelated-targets")
            })
            .expect("fixture must contain the resolved rename case");

        let temporary = TempDir::new();
        let vault_path = temporary.0.join("vault");
        let app_data_path = temporary.0.join("app-data");
        fs::create_dir(&vault_path).unwrap();
        fs::create_dir(&app_data_path).unwrap();
        let mut originals = Vec::new();
        for file in case["files"].as_array().expect("fixture files") {
            let relative_path = PathBuf::from(file["relative_path"].as_str().unwrap());
            let source = file["source"].as_str().unwrap().as_bytes().to_vec();
            let path = vault_path.join(&relative_path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, &source).unwrap();
            originals.push((relative_path, source));
        }

        let old_path = PathBuf::from(case["old_path"].as_str().unwrap());
        let new_path = PathBuf::from(case["new_path"].as_str().unwrap());
        let rollback = case["rollback"]
            .as_object()
            .expect("fixture rollback contract");
        let fail_on_path = PathBuf::from(rollback["fail_on_path"].as_str().unwrap());
        let prior_write_path = rollback["must_restore_prior_write_to"].as_str().unwrap();
        fs::create_dir_all(vault_path.join(&new_path).parent().unwrap()).unwrap();

        let mut store = VaultStore::open(&vault_path, &app_data_path).unwrap();
        store.fail_replace_path = Some(fail_on_path);
        let preview = store
            .root()
            .build_rename_preview(&old_path, &new_path)
            .unwrap();

        let error = store.apply_rename_preview(&preview).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("injected atomic replace failure")
        );
        for (relative_path, original) in &originals {
            assert_eq!(fs::read(vault_path.join(relative_path)).unwrap(), *original);
        }
        assert!(vault_path.join(&old_path).exists());
        assert!(!vault_path.join(&new_path).exists());

        let journal = fs::read_to_string(app_data_path.join("journal.jsonl")).unwrap();
        let records: Vec<Value> = journal
            .lines()
            .map(|line| serde_json::from_str(line).expect("journal line must be valid JSON"))
            .collect();
        let committed_prior_writes = records
            .iter()
            .filter(|record| {
                record["operation"].as_str() == Some("write")
                    && record["relative_path"].as_str() == Some(prior_write_path)
                    && record["state"].as_str() == Some("committed")
            })
            .count();
        assert_eq!(
            committed_prior_writes, 2,
            "the earlier fixture reference write must commit and then be restored"
        );
        assert!(records.iter().any(|record| {
            record["operation"].as_str() == Some("rename")
                && record["state"].as_str() == Some("prepared")
        }));
        assert!(records.iter().any(|record| {
            record["operation"].as_str() == Some("rename")
                && record["state"].as_str() == Some("rolled_back")
        }));
    }

    #[test]
    fn rename_refuses_an_existing_destination_without_changing_either_file() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        fs::create_dir(vault_temp.0.join("Archive")).unwrap();
        let original = b"# Old\n";
        let destination = b"destination stays\n";
        fs::write(vault_temp.0.join("Old.md"), original).unwrap();
        fs::write(vault_temp.0.join("Archive/New.md"), destination).unwrap();
        let store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let preview = store
            .root()
            .build_rename_preview("Old.md", "Archive/New.md")
            .unwrap();

        let error = store.apply_rename_preview(&preview).unwrap_err();

        assert!(matches!(error, VaultError::RenameDestinationExists(_)));
        assert_eq!(fs::read(vault_temp.0.join("Old.md")).unwrap(), original);
        assert_eq!(
            fs::read(vault_temp.0.join("Archive/New.md")).unwrap(),
            destination
        );
        assert!(!app_data_temp.0.join("journal.jsonl").exists());
    }

    #[test]
    fn failed_rename_restores_prior_writes_and_moves_source_back() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        fs::create_dir(vault_temp.0.join("Archive")).unwrap();
        for name in ["A.md", "B.md"] {
            fs::write(vault_temp.0.join(name), b"[[Old]]\n").unwrap();
        }
        let old_path = vault_temp.0.join("Old.md");
        fs::write(&old_path, b"# Old\n").unwrap();
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store.fail_replace_path = Some(PathBuf::from("B.md"));
        let preview = store
            .root()
            .build_rename_preview("Old.md", "Archive/New.md")
            .unwrap();

        let error = store.apply_rename_preview(&preview).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("injected atomic replace failure")
        );
        assert!(old_path.exists());
        assert!(!vault_temp.0.join("Archive/New.md").exists());
        assert_eq!(fs::read(vault_temp.0.join("A.md")).unwrap(), b"[[Old]]\n");
        assert_eq!(fs::read(vault_temp.0.join("B.md")).unwrap(), b"[[Old]]\n");
        let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
        assert!(journal.contains("\"operation\":\"rename\",\"state\":\"rolled_back\""));
    }

    #[test]
    fn failed_rename_commit_journal_rolls_back_reference_writes_and_source_move() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        fs::create_dir(vault_temp.0.join("Archive")).unwrap();
        let index_path = vault_temp.0.join("Index.md");
        let old_path = vault_temp.0.join("Old.md");
        let index = b"[[Old]]\n";
        let source = b"# Old\n";
        fs::write(&index_path, index).unwrap();
        fs::write(&old_path, source).unwrap();
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        store.fail_rename_committed_journal = true;
        let preview = store
            .root()
            .build_rename_preview("Old.md", "Archive/New.md")
            .unwrap();

        let error = store.apply_rename_preview(&preview).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("injected rename commit journal failure")
        );
        assert_eq!(fs::read(&index_path).unwrap(), index);
        assert_eq!(fs::read(&old_path).unwrap(), source);
        assert!(!vault_temp.0.join("Archive/New.md").exists());
        let journal = fs::read_to_string(app_data_temp.0.join("journal.jsonl")).unwrap();
        assert!(journal.contains("\"operation\":\"rename\",\"state\":\"prepared\""));
        assert!(journal.contains("\"operation\":\"rename\",\"state\":\"rolled_back\""));
        assert!(!journal.contains("\"operation\":\"rename\",\"state\":\"committed\""));
    }

    #[test]
    fn rename_rollback_preserves_an_external_reference_edit() {
        let vault_temp = TempDir::new();
        let app_data_temp = TempDir::new();
        fs::create_dir(vault_temp.0.join("Archive")).unwrap();
        fs::write(vault_temp.0.join("A.md"), b"[[Old]]\n").unwrap();
        fs::write(vault_temp.0.join("B.md"), b"[[Old]]\n").unwrap();
        let old_path = vault_temp.0.join("Old.md");
        fs::write(&old_path, b"# Old\n").unwrap();
        let mut store = VaultStore::open(&vault_temp.0, &app_data_temp.0).unwrap();
        let external = b"external edit\n";
        store.fail_replace_path = Some(PathBuf::from("B.md"));
        store.external_change_on_failure = Some((PathBuf::from("A.md"), external.to_vec()));
        let preview = store
            .root()
            .build_rename_preview("Old.md", "Archive/New.md")
            .unwrap();

        let error = store.apply_rename_preview(&preview).unwrap_err();

        assert!(matches!(
            error,
            VaultError::RenameTransactionRecoveryRequired { .. }
        ));
        assert!(old_path.exists());
        assert!(!vault_temp.0.join("Archive/New.md").exists());
        assert_eq!(fs::read(vault_temp.0.join("A.md")).unwrap(), external);
        assert_eq!(fs::read(vault_temp.0.join("B.md")).unwrap(), b"[[Old]]\n");
        let preserved_external_edit = fs::read_dir(app_data_temp.0.join("conflicts"))
            .unwrap()
            .map(Result::unwrap)
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == std::ffi::OsStr::new("incoming"))
            })
            .any(|entry| fs::read(entry.path()).is_ok_and(|bytes| bytes.as_slice() == external));
        assert!(preserved_external_edit);
    }
}
