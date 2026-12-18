//! File → Open Recent: the last files opened or saved, newest first, kept in `recent.json` in the settings folder
//! (`SHADERPAINT_SETTINGS_DIR`, else `%LOCALAPPDATA%\ShaderPaint`). A missing or unreadable file is an empty list;
//! saving is atomic and its errors are only reported back (the list is a convenience).

use std::path::{Component, Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::project;

/// How many files the list keeps.
pub const CAPACITY: usize = 10;

const FILE_NAME: &str = "recent.json";

pub fn settings_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SHADERPAINT_SETTINGS_DIR") {
        return PathBuf::from(dir);
    }
    let base: PathBuf = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("ShaderPaint")
}

#[derive(Serialize, Deserialize, Default)]
struct RecentJson {
    files: Vec<PathBuf>,
}

/// The list, newest first, and where it is stored.
#[derive(Clone, Debug)]
pub struct RecentFiles {
    pub files: Vec<PathBuf>,
    folder: PathBuf,
}

/// A path for comparison: absolute, `.` and `..` resolved, separators unified, lowercase (Windows paths ignore case).
pub fn comparison_key(path: &Path) -> String {
    let absolute: PathBuf = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut parts: Vec<String> = Vec::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            other => parts.push(other.as_os_str().to_string_lossy().replace('/', "\\")),
        }
    }
    parts.join("\\").replace("\\\\", "\\").to_lowercase()
}

impl RecentFiles {
    /// The list stored in `folder` (empty when there is none or it can't be read).
    pub fn load(folder: &Path) -> RecentFiles {
        let files: Vec<PathBuf> = std::fs::read(folder.join(FILE_NAME))
            .ok()
            .and_then(|bytes: Vec<u8>| serde_json::from_slice::<RecentJson>(&bytes).ok())
            .map(|json: RecentJson| json.files)
            .unwrap_or_default();
        let mut recent: RecentFiles = RecentFiles { files: Vec::new(), folder: folder.to_path_buf() };
        // Oldest first, so the newest ends on top; duplicates and extra entries go
        for file in files.into_iter().rev() {
            recent.push(file);
        }
        recent
    }

    /// `load` from `settings_dir()`.
    pub fn load_default() -> RecentFiles {
        RecentFiles::load(&settings_dir())
    }

    fn push(&mut self, path: PathBuf) {
        let key: String = comparison_key(&path);
        self.files.retain(|file: &PathBuf| comparison_key(file) != key);
        self.files.insert(0, path);
        self.files.truncate(CAPACITY);
    }

    /// Puts `path` on top (moving it there if listed) and saves the list.
    pub fn add(&mut self, path: &Path) -> Result<()> {
        let path: PathBuf = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        self.push(path);
        self.save()
    }

    pub fn clear(&mut self) -> Result<()> {
        self.files.clear();
        self.save()
    }

    fn save(&self) -> Result<()> {
        std::fs::create_dir_all(&self.folder)?;
        let json: RecentJson = RecentJson { files: self.files.clone() };
        project::write_atomically(&self.folder.join(FILE_NAME), |writer| {
            serde_json::to_writer_pretty(writer, &json)?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder: PathBuf = std::env::temp_dir().join(format!("shaderpaint-recent-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder
    }

    #[test]
    fn newest_first_moved_to_top_capped_and_kept() {
        let dir: PathBuf = folder("order");
        let mut recent: RecentFiles = RecentFiles::load(&dir);
        assert!(recent.files.is_empty(), "no file: empty list");
        for index in 0..12 {
            recent.add(&dir.join(format!("image{index}.png"))).expect("add");
        }
        assert_eq!(recent.files.len(), CAPACITY);
        assert_eq!(recent.files[0], dir.join("image11.png"));
        assert_eq!(recent.files[CAPACITY - 1], dir.join("image2.png"), "the oldest went");
        recent.add(&dir.join("image5.png")).expect("again");
        assert_eq!(recent.files[0], dir.join("image5.png"), "re-opened: on top");
        assert_eq!(recent.files.len(), CAPACITY, "not listed twice");
        let reloaded: RecentFiles = RecentFiles::load(&dir);
        assert_eq!(reloaded.files, recent.files, "saved and read back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paths_match_whatever_their_case_and_spelling() {
        let dir: PathBuf = folder("case");
        let mut recent: RecentFiles = RecentFiles::load(&dir);
        recent.add(&dir.join("Sub").join("Noise.DDS")).expect("add");
        recent.add(&dir.join("other.png")).expect("add");
        let respelled: PathBuf = PathBuf::from(
            dir.join("sub").join(".").join("x").join("..").join("noise.dds").to_string_lossy().replace('\\', "/"),
        );
        recent.add(&respelled).expect("add again");
        assert_eq!(recent.files.len(), 2, "the same file: {:?}", recent.files);
        assert_eq!(comparison_key(&recent.files[0]), comparison_key(&dir.join("Sub").join("Noise.DDS")));
        recent.clear().expect("clear");
        assert!(RecentFiles::load(&dir).files.is_empty(), "cleared and saved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_file_is_an_empty_list() {
        let dir: PathBuf = folder("broken");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join(FILE_NAME), b"{ not json").expect("write");
        assert!(RecentFiles::load(&dir).files.is_empty());
        std::fs::write(dir.join(FILE_NAME), b"{\"files\": 7}").expect("write");
        assert!(RecentFiles::load(&dir).files.is_empty());
        // Missing files stay listed (the menu shows them disabled)
        let mut recent: RecentFiles = RecentFiles::load(&dir);
        recent.add(&dir.join("gone.png")).expect("add");
        assert_eq!(RecentFiles::load(&dir).files, vec![dir.join("gone.png")]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
