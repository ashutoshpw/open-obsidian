//! Read-only vault access for command-line and agent clients.
//!
//! [`VaultReader`] opens the vault without an app-data directory, so it cannot write, journal or
//! run write recovery. Application and repository metadata folders are never listed or read.
//! A note whose `visibility` is `private` or cannot be read is treated the same way: nothing a
//! [`VaultReader`] returns names it or quotes it.

use crate::index::{VaultIndex, slash_path};
use crate::retrieval::{Passage, SearchOptions, is_excluded, is_private, search_passages};
use openobsidian_vault::{VaultBoundedRead, VaultError, VaultRoot};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Largest note or file, in bytes, that read-only clients load.
pub const MAX_READER_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Failure of a read-only vault request.
#[derive(Debug, thiserror::Error)]
pub enum VaultReaderError {
    /// The path is inside `.obsidian`, `.git` or `.trash`, or names a private note.
    #[error("path is not readable by clients: {0}")]
    Refused(String),
    #[error("file exceeds the {MAX_READER_FILE_BYTES} byte read limit: {0}")]
    TooLarge(String),
    #[error("file is not valid UTF-8 text: {0}")]
    NotText(String),
    #[error(transparent)]
    Vault(#[from] VaultError),
    #[error("could not list the vault: {0}")]
    List(#[from] std::io::Error),
}

/// One text file read from the vault.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderNote {
    /// Slash-separated vault-relative path.
    pub path: String,
    /// SHA-256 of the returned bytes.
    pub revision_sha256: String,
    pub content: String,
}

/// Ranked passages and the files the search could not read.
#[derive(Clone, Debug, PartialEq)]
pub struct VaultSearch {
    pub passages: Vec<Passage>,
    /// Notes and folders (with a trailing `/`) that were not searched, sorted.
    pub skipped: Vec<String>,
    /// Problems with the vault's metadata, such as a `supersedes` cycle.
    pub warnings: Vec<String>,
}

/// A vault opened for reading only.
#[derive(Clone, Debug)]
pub struct VaultReader {
    root: VaultRoot,
    /// Set only for the app's own checks, on behalf of the person who owns the vault.
    show_private: bool,
}

/// The files of a vault as clients may see them.
pub(crate) struct Listing {
    /// Every listed file, including private notes, so that links to those still resolve.
    pub files: Vec<String>,
    /// Notes clients may not see.
    pub private: BTreeSet<String>,
    /// Folders (with a trailing `/`) that could not be listed.
    pub skipped: Vec<String>,
}

impl VaultReader {
    /// Opens an existing vault. Nothing is created or modified.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, VaultError> {
        Ok(Self {
            root: VaultRoot::open(root)?,
            show_private: false,
        })
    }

    /// Opens a vault for work the person does in the app, which private notes stay part of.
    pub(crate) fn open_for_owner(root: impl AsRef<Path>) -> Result<Self, VaultError> {
        Ok(Self {
            show_private: true,
            ..Self::open(root)?
        })
    }

    /// Reads one UTF-8 file, refusing hidden folders, symlinks and paths outside the vault.
    pub fn read(&self, relative_path: &str) -> Result<ReaderNote, VaultReaderError> {
        let path = self.checked_path(relative_path)?;
        let read = self
            .root
            .read_preview_with_limit(&path, MAX_READER_FILE_BYTES)?;
        if !self.show_private
            && is_note(&slash_path(&path))
            && is_private(read.source.as_bytes(), read.truncated)
        {
            return Err(VaultReaderError::Refused(relative_path.to_owned()));
        }
        let Some(revision_sha256) = read.revision_sha256 else {
            return Err(VaultReaderError::TooLarge(slash_path(&path)));
        };
        let content = String::from_utf8(read.source.into_bytes())
            .map_err(|_| VaultReaderError::NotText(slash_path(&path)))?;
        Ok(ReaderNote {
            path: slash_path(&path),
            revision_sha256,
            content,
        })
    }

    /// Validates an existing file path and returns it in the form used by [`VaultIndex`].
    pub fn resolve(&self, relative_path: &str) -> Result<String, VaultReaderError> {
        let path = self.checked_path(relative_path)?;
        if !self.show_private && is_note(&slash_path(&path)) && self.private_file(&path)? {
            return Err(VaultReaderError::Refused(relative_path.to_owned()));
        }
        Ok(slash_path(&path))
    }

    /// Searches the readable notes by passage; see [`search_passages`] for what is left out.
    pub fn search(
        &self,
        query: &str,
        options: &SearchOptions,
    ) -> Result<VaultSearch, VaultReaderError> {
        let (files, mut skipped) = self.files()?;
        // Private notes are read too: one that supersedes another note still replaces it. The
        // ranking leaves them out.
        let owner = Self {
            show_private: true,
            ..self.clone()
        };
        let mut notes = Vec::new();
        for path in files.into_iter().filter(|path| is_note(path)) {
            match owner.read(&path) {
                Ok(note) => notes.push(note),
                Err(_) if self.hides(&path) => {}
                Err(_) => skipped.push(path),
            }
        }
        // Do not name what the caller asked to leave out.
        skipped.retain(|path| !is_excluded(path.trim_end_matches('/'), &options.exclude));
        skipped.sort();
        let ranked = search_passages(&notes, query, options);
        Ok(VaultSearch {
            passages: ranked.passages,
            warnings: ranked.warnings,
            skipped,
        })
    }

    /// Indexes the readable files of the vault. Symlinks are not followed.
    ///
    /// Notes that are too large, unreadable or not UTF-8 are listed in [`VaultIndex::skipped`],
    /// as are folders (with a trailing `/`) that could not be listed.
    pub fn index(&self) -> Result<VaultIndex, VaultReaderError> {
        let Listing {
            files,
            mut private,
            skipped: mut unread,
        } = self.listing()?;
        let mut notes = Vec::new();
        for path in files.iter().filter(|path| is_note(path)) {
            match self
                .root
                .read_regular_file_bounded(path, MAX_READER_FILE_BYTES as u64)
            {
                Ok(VaultBoundedRead::Read { bytes, .. }) => {
                    if !self.show_private && is_private(&bytes, false) {
                        private.insert(path.clone());
                    } else {
                        notes.push((path.clone(), bytes));
                    }
                }
                Ok(VaultBoundedRead::TooLarge { .. }) | Err(_) => {
                    if self.hides(path) {
                        private.insert(path.clone());
                    } else {
                        unread.push(path.clone());
                    }
                }
            }
        }
        let mut index = VaultIndex::build(files, notes);
        index.hide(&private);
        index.skipped.extend(unread);
        index.skipped.sort();
        Ok(index)
    }

    /// True when `path` is a private note that this reader must not show.
    pub(crate) fn hides(&self, path: &str) -> bool {
        !self.show_private
            && is_note(path)
            && self
                .checked_path(path)
                .is_ok_and(|path| self.private_file(&path).unwrap_or(false))
    }

    /// Whether a checked file's frontmatter keeps it private, however large the file is.
    fn private_file(&self, path: &Path) -> Result<bool, VaultError> {
        let read = self
            .root
            .read_preview_with_limit(path, MAX_READER_FILE_BYTES)?;
        Ok(is_private(read.source.as_bytes(), read.truncated))
    }

    /// The files of the vault, with the set of private notes left for the caller to fill as it
    /// reads them.
    pub(crate) fn listing(&self) -> Result<Listing, VaultReaderError> {
        let (files, skipped) = self.files()?;
        Ok(Listing {
            files,
            private: BTreeSet::new(),
            skipped,
        })
    }

    pub(crate) fn root(&self) -> &VaultRoot {
        &self.root
    }

    /// The readable files of the vault, and the folders that could not be listed.
    pub(crate) fn files(&self) -> Result<(Vec<String>, Vec<String>), VaultReaderError> {
        let mut files = Vec::new();
        let mut skipped = Vec::new();
        list_files(self.root.path(), Path::new(""), &mut files, &mut skipped)?;
        Ok((files, skipped))
    }

    /// True when nothing is at a vault-relative path.
    pub(crate) fn is_missing(&self, relative_path: &str) -> bool {
        fs::symlink_metadata(self.root.path().join(relative_path))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }

    /// Checks where a file that does not exist yet would be created and returns its path. The
    /// deepest existing folder is checked in its canonical form, so an alias of a hidden folder
    /// is refused, as is a symlink on the way.
    pub(crate) fn new_file_path(&self, relative_path: &str) -> Result<String, VaultReaderError> {
        self.unused_file_path(relative_path)?
            .ok_or_else(|| VaultReaderError::Refused(relative_path.to_owned()))
    }

    /// Like [`Self::new_file_path`], but `None` when something is already at the path. A path
    /// that is refused is refused before the disk says whether anything is there.
    pub(crate) fn unused_file_path(
        &self,
        relative_path: &str,
    ) -> Result<Option<String>, VaultReaderError> {
        let refused = || VaultReaderError::Refused(relative_path.to_owned());
        let mut names = Vec::new();
        for component in Path::new(&relative_path.replace('\\', "/")).components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) => names.push(name.to_owned()),
                _ => return Err(refused()),
            }
        }
        if names.is_empty() || is_hidden_from_clients(&names.iter().collect::<PathBuf>()) {
            return Err(refused());
        }
        let mut existing = self.root.path().to_path_buf();
        let mut depth = 0;
        while depth < names.len() {
            let next = existing.join(&names[depth]);
            match fs::symlink_metadata(&next) {
                Ok(metadata) if metadata.is_dir() => existing = next,
                Ok(metadata) if metadata.is_file() && depth + 1 == names.len() => return Ok(None),
                Ok(_) => return Err(refused()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
            depth += 1;
        }
        let canonical = fs::canonicalize(&existing)?;
        let mut relative = canonical
            .strip_prefix(self.root.path())
            .map_err(|_| refused())?
            .to_path_buf();
        relative.extend(&names[depth..]);
        if is_hidden_from_clients(&relative) {
            return Err(refused());
        }
        Ok((depth < names.len()).then(|| slash_path(&relative)))
    }

    /// Checks a folder that need not exist and returns it as a path prefix.
    pub(crate) fn context_folder(&self, folder: &str) -> Result<String, VaultReaderError> {
        let requested = PathBuf::from(folder.replace('\\', "/"));
        let mut prefix = String::new();
        for component in requested.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) if !is_hidden_from_clients(Path::new(name)) => {
                    prefix.push_str(&name.to_string_lossy());
                    prefix.push('/');
                }
                _ => return Err(VaultReaderError::Refused(folder.to_owned())),
            }
        }
        Ok(prefix)
    }

    fn checked_path(&self, relative_path: &str) -> Result<PathBuf, VaultReaderError> {
        let requested = PathBuf::from(relative_path.replace('\\', "/"));
        if is_hidden_from_clients(&requested) {
            return Err(VaultReaderError::Refused(relative_path.to_owned()));
        }
        // Check the canonical form too: a filesystem alias (letter case, Windows short name)
        // can reach a hidden folder under another spelling.
        let canonical = self.root.resolve_regular_file_path(&requested)?;
        let relative = canonical
            .strip_prefix(self.root.path())
            .map_err(|_| VaultError::OutsideRoot(requested.clone()))?;
        if is_hidden_from_clients(relative) {
            return Err(VaultReaderError::Refused(relative_path.to_owned()));
        }
        Ok(relative.to_path_buf())
    }
}

pub(crate) fn is_note(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

/// True when any component names `.git`, `.trash` or an `.obsidian` / `.obsidian-*` folder.
fn is_hidden_from_clients(path: &Path) -> bool {
    path.components().any(|component| {
        let Component::Normal(name) = component else {
            return false;
        };
        // Windows ignores trailing dots and spaces, and common filesystems ignore case.
        let name = name
            .to_string_lossy()
            .trim_end_matches(['.', ' '])
            .to_ascii_lowercase();
        matches!(name.as_str(), ".git" | ".trash" | ".obsidian") || name.starts_with(".obsidian-")
    })
}

/// Collects the files below `directory`. Only a failure to list the vault root is an error:
/// a subfolder that is unreadable or vanished during the walk is added to `skipped`.
fn list_files(
    root: &Path,
    directory: &Path,
    output: &mut Vec<String>,
    skipped: &mut Vec<String>,
) -> std::io::Result<()> {
    let is_root = directory.as_os_str().is_empty();
    let mut skip = |error: std::io::Error| {
        if is_root {
            return Err(error);
        }
        skipped.push(format!("{}/", slash_path(directory)));
        Ok(())
    };
    let entries = match fs::read_dir(root.join(directory)) {
        Ok(entries) => entries,
        Err(error) => return skip(error),
    };
    let mut folders = Vec::new();
    for entry in entries {
        let entry = match entry.and_then(|entry| Ok((entry.file_name(), entry.file_type()?))) {
            Ok(entry) => entry,
            Err(error) => {
                skip(error)?;
                break;
            }
        };
        let (name, file_type) = entry;
        let relative = directory.join(name);
        // Names that are not UTF-8 cannot be addressed by a client.
        if relative.to_str().is_none() || is_hidden_from_clients(&relative) {
            continue;
        }
        if file_type.is_dir() {
            folders.push(relative);
        } else if file_type.is_file() {
            output.push(slash_path(&relative));
        }
    }
    for folder in folders {
        list_files(root, &folder, output, skipped)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    struct TempTree(PathBuf);

    impl TempTree {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "openobsidian-reader-{}-{}",
                std::process::id(),
                NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir_all(path.join("vault")).unwrap();
            Self(path)
        }

        fn write(&self, relative: &str, bytes: &[u8]) {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        fn reader(&self) -> VaultReader {
            VaultReader::open(self.0.join("vault")).unwrap()
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reads_a_note_with_its_revision() {
        let temp = TempTree::new();
        temp.write("vault/dir/a.md", b"abc");
        let note = temp.reader().read("dir\\a.md").unwrap();
        assert_eq!(note.path, "dir/a.md");
        assert_eq!(note.content, "abc");
        assert_eq!(
            note.revision_sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hidden_folders_are_refused_and_not_indexed() {
        let temp = TempTree::new();
        let hidden = [
            ".obsidian/app.json",
            ".obsidian-mobile/n.md",
            ".git/config",
            ".trash/old.md",
            "sub/.Trash/old.md",
            "sub/.git/n.md",
        ];
        for path in hidden {
            temp.write(&format!("vault/{path}"), b"#secret [[a]]");
        }
        temp.write("vault/a.md", b"visible");
        let reader = temp.reader();
        for path in hidden.iter().chain(&[".GIT/config", ".git./config"]) {
            assert!(
                matches!(reader.read(path), Err(VaultReaderError::Refused(_))),
                "{path}"
            );
            assert!(reader.resolve(path).is_err(), "{path}");
        }
        let index = reader.index().unwrap();
        assert_eq!(index.files(), ["a.md"]);
        assert!(index.tag_counts().is_empty());
        assert!(index.backlinks("a.md").is_empty());
    }

    #[test]
    fn paths_outside_the_vault_are_refused() {
        let temp = TempTree::new();
        temp.write("outside.md", b"secret");
        temp.write("vault/a.md", b"visible");
        let reader = temp.reader();
        let absolute = temp.0.join("outside.md");
        for path in [
            "../outside.md",
            "a.md/../../outside.md",
            absolute.to_str().unwrap(),
            "",
        ] {
            assert!(reader.read(path).is_err(), "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_neither_read_nor_indexed() {
        use std::os::unix::fs::symlink;

        let temp = TempTree::new();
        temp.write("outside/secret.md", b"secret");
        temp.write("vault/.git/secret.md", b"secret");
        temp.write("vault/a.md", b"visible");
        symlink(temp.0.join("outside"), temp.0.join("vault/linked")).unwrap();
        symlink(temp.0.join("vault/.git"), temp.0.join("vault/alias")).unwrap();
        let reader = temp.reader();
        assert!(reader.read("linked/secret.md").is_err());
        assert!(reader.read("alias/secret.md").is_err());
        assert_eq!(reader.index().unwrap().files(), ["a.md"]);
    }

    #[test]
    fn a_vanished_subfolder_is_skipped_but_a_missing_root_fails() {
        let temp = TempTree::new();
        let root = temp.0.join("vault");
        let (mut files, mut skipped) = (Vec::new(), Vec::new());
        list_files(&root, Path::new("gone/sub"), &mut files, &mut skipped).unwrap();
        assert_eq!(skipped, ["gone/sub/"]);
        assert!(files.is_empty());
        let missing = temp.0.join("missing");
        assert!(list_files(&missing, Path::new(""), &mut files, &mut skipped).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_subfolder_is_skipped() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempTree::new();
        temp.write("vault/a.md", b"visible");
        temp.write("vault/locked/b.md", b"hidden by permissions");
        let locked = temp.0.join("vault/locked");
        let set_mode = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode));
        set_mode(0o000).unwrap();
        // A privileged user can still list the folder; there is nothing to assert then.
        let privileged = fs::read_dir(&locked).is_ok();
        let index = temp.reader().index();
        set_mode(0o755).unwrap();
        if !privileged {
            let index = index.unwrap();
            assert_eq!(index.files(), ["a.md"]);
            assert_eq!(index.skipped, ["locked/"]);
        }
    }

    #[test]
    fn large_and_binary_files_are_reported() {
        let temp = TempTree::new();
        temp.write("vault/big.md", &vec![b'a'; MAX_READER_FILE_BYTES + 1]);
        temp.write("vault/bad.md", &[0xff, 0xfe]);
        let reader = temp.reader();
        assert!(matches!(
            reader.read("big.md"),
            Err(VaultReaderError::TooLarge(_))
        ));
        assert!(matches!(
            reader.read("bad.md"),
            Err(VaultReaderError::NotText(_))
        ));
        assert_eq!(reader.index().unwrap().skipped, ["bad.md", "big.md"]);
    }
}
