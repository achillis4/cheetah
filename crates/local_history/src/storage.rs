use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use util::ResultExt as _;
use uuid::Uuid;

const INDEX_FILE: &str = "entries.json";
/// Saves in quick succession, such as those of autosave, only keep the last one.
const MERGE_WINDOW_MILLISECONDS: i64 = 10_000;

/// Why the contents of a file were kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionKind {
    Saved,
    /// The file was about to be edited, and its contents didn't come from a save in the app.
    BeforeEditing,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub id: Uuid,
    /// Milliseconds since the Unix epoch
    pub saved_at: i64,
    pub kind: VersionKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileWithHistory {
    pub path: PathBuf,
    pub latest: Version,
}

/// Oldest version first
#[derive(Serialize, Deserialize)]
struct Index {
    path: PathBuf,
    versions: Vec<Version>,
}

/// Keeps a folder for every file, with one plain file for each of its versions.
pub(crate) struct Storage {
    root: PathBuf,
}

impl Storage {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn folder(&self, path: &Path) -> PathBuf {
        let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
        self.root.join(format!("{digest:x}"))
    }

    fn read_index(folder: &Path) -> Result<Option<Index>> {
        match fs::read(folder.join(INDEX_FILE)) {
            Ok(contents) => Ok(Some(serde_json::from_slice(&contents)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn write_index(folder: &Path, index: &Index) -> Result<()> {
        let temporary = folder.join(format!("{INDEX_FILE}.new"));
        fs::write(&temporary, serde_json::to_vec(index)?)?;
        fs::rename(temporary, folder.join(INDEX_FILE))?;
        Ok(())
    }

    /// The versions have copies of files that other users of the computer may not be allowed to read.
    fn create_folder(&self, folder: &Path) -> Result<()> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder
            .create(folder)
            .with_context(|| format!("creating {}", folder.display()))
    }

    /// Returns whether the history changed.
    pub(crate) fn record(
        &self,
        path: &Path,
        contents: &str,
        kind: VersionKind,
        saved_at: i64,
        limit: usize,
    ) -> Result<bool> {
        if limit == 0 {
            return Ok(false);
        }
        let folder = self.folder(path);
        // A damaged list should not end the history of its file.
        let mut index = Self::read_index(&folder)
            .log_err()
            .flatten()
            .unwrap_or_else(|| Index {
                path: path.to_path_buf(),
                versions: Vec::new(),
            });
        let mut replaced = Vec::new();
        if let Some(last) = index.versions.last() {
            if fs::read(folder.join(last.id.to_string()))
                .is_ok_and(|last| last == contents.as_bytes())
            {
                return Ok(false);
            }
            if last.kind == VersionKind::Saved
                && kind == VersionKind::Saved
                && (0..MERGE_WINDOW_MILLISECONDS).contains(&(saved_at - last.saved_at))
            {
                replaced.extend(index.versions.pop());
            }
        }

        self.create_folder(&folder)?;
        let version = Version {
            id: Uuid::new_v4(),
            saved_at,
            kind,
        };
        fs::write(folder.join(version.id.to_string()), contents)?;
        index.versions.push(version);
        replaced.extend(
            index
                .versions
                .drain(..index.versions.len().saturating_sub(limit)),
        );
        Self::write_index(&folder, &index)?;
        for version in replaced {
            fs::remove_file(folder.join(version.id.to_string())).log_err();
        }
        Ok(true)
    }

    /// The versions of a file, newest first
    pub(crate) fn versions(&self, path: &Path) -> Result<Vec<Version>> {
        let index = Self::read_index(&self.folder(path))?;
        Ok(index.map_or_else(Vec::new, |index| index.versions.into_iter().rev().collect()))
    }

    pub(crate) fn contents(&self, path: &Path, id: Uuid) -> Result<String> {
        Ok(fs::read_to_string(self.folder(path).join(id.to_string()))?)
    }

    pub(crate) fn delete(&self, path: &Path, id: Uuid) -> Result<()> {
        let folder = self.folder(path);
        let Some(mut index) = Self::read_index(&folder)? else {
            return Ok(());
        };
        index.versions.retain(|version| version.id != id);
        if index.versions.is_empty() {
            return self.delete_all(path);
        }
        Self::write_index(&folder, &index)?;
        fs::remove_file(folder.join(id.to_string()))?;
        Ok(())
    }

    pub(crate) fn delete_all(&self, path: &Path) -> Result<()> {
        match fs::remove_dir_all(self.folder(path)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Follows a file that was renamed. A copy under another name leaves the history as it is.
    pub(crate) fn rename(&self, old_path: &Path, new_path: &Path) -> Result<()> {
        let old_folder = self.folder(old_path);
        let new_folder = self.folder(new_path);
        let Some(mut index) = Self::read_index(&old_folder)? else {
            return Ok(());
        };
        if new_folder.exists() {
            return Ok(());
        }
        fs::rename(&old_folder, &new_folder)?;
        index.path = new_path.to_path_buf();
        Self::write_index(&new_folder, &index)
    }

    /// Every file with a history, the most recently saved first
    pub(crate) fn files(&self) -> Result<Vec<FileWithHistory>> {
        let folders = match fs::read_dir(&self.root) {
            Ok(folders) => folders,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut files = Vec::new();
        for folder in folders {
            if let Some(mut index) = Self::read_index(&folder?.path()).log_err().flatten()
                && let Some(latest) = index.versions.pop()
            {
                files.push(FileWithHistory {
                    path: index.path,
                    latest,
                });
            }
        }
        files.sort_by_key(|file| std::cmp::Reverse(file.latest.saved_at));
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAVED: VersionKind = VersionKind::Saved;

    fn storage() -> (tempfile::TempDir, Storage) {
        let directory = tempfile::tempdir().expect("temporary folder");
        let storage = Storage::new(directory.path().join("history"));
        (directory, storage)
    }

    fn all_contents(storage: &Storage, path: &Path) -> Vec<String> {
        storage
            .versions(path)
            .expect("versions")
            .iter()
            .map(|version| storage.contents(path, version.id).expect("contents"))
            .collect()
    }

    #[test]
    fn test_versions_are_merged_and_limited() -> Result<()> {
        let (_directory, storage) = storage();
        let path = Path::new("/project/a.txt");
        assert!(storage.versions(path)?.is_empty());

        assert!(storage.record(path, "original", VersionKind::BeforeEditing, 0, 3)?);
        assert!(storage.record(path, "one", SAVED, 1_000, 3)?);
        assert!(!storage.record(path, "one", SAVED, 20_000, 3)?);
        assert!(storage.record(path, "two", SAVED, 5_000, 3)?);
        assert_eq!(all_contents(&storage, path), ["two", "original"]);

        for (index, contents) in ["three", "four", "five"].into_iter().enumerate() {
            storage.record(path, contents, SAVED, 100_000 * (index as i64 + 1), 3)?;
        }
        assert_eq!(all_contents(&storage, path), ["five", "four", "three"]);
        let kept_files = fs::read_dir(storage.folder(path))?.count();
        assert_eq!(kept_files, 4, "three versions and the list of them");
        assert!(!storage.record(path, "six", SAVED, 900_000, 0)?);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&storage.root)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        Ok(())
    }

    #[test]
    fn test_deleting_renaming_and_listing() -> Result<()> {
        let (_directory, storage) = storage();
        let [a, b, c] = ["/a", "/b", "/c"].map(Path::new);
        assert!(storage.files()?.is_empty());
        storage.record(a, "a1", SAVED, 0, 9)?;
        storage.record(a, "a2", SAVED, 50_000, 9)?;
        storage.record(b, "b1", SAVED, 90_000, 9)?;
        let paths = |storage: &Storage| {
            anyhow::Ok(
                storage
                    .files()?
                    .into_iter()
                    .map(|file| file.path)
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(paths(&storage)?, [b, a]);

        storage.rename(a, b)?;
        assert_eq!(all_contents(&storage, b), ["b1"], "a history is never lost");
        storage.rename(a, c)?;
        assert_eq!(paths(&storage)?, [b, c]);
        assert!(all_contents(&storage, a).is_empty());

        let oldest = storage.versions(c)?.pop().context("a version")?;
        storage.delete(c, oldest.id)?;
        assert_eq!(all_contents(&storage, c), ["a2"]);
        let last = storage.versions(c)?.pop().context("a version")?;
        storage.delete(c, last.id)?;
        storage.delete_all(b)?;
        storage.delete_all(b)?;
        assert!(storage.files()?.is_empty());
        assert_eq!(fs::read_dir(&storage.root)?.count(), 0);
        Ok(())
    }

    #[test]
    fn test_a_damaged_list_does_not_stop_the_history() -> Result<()> {
        let (_directory, storage) = storage();
        let path = Path::new("/a");
        storage.record(path, "one", SAVED, 0, 9)?;
        fs::write(storage.folder(path).join(INDEX_FILE), "not json")?;
        assert!(storage.versions(path).is_err());
        storage.record(path, "two", SAVED, 50_000, 9)?;
        assert_eq!(all_contents(&storage, path), ["two"]);
        Ok(())
    }
}
