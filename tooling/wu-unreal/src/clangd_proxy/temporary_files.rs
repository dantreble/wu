use anyhow::{Context as _, Result};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

const FOLDER: &str = "wu-unreal-clangd";

/// Where one clangd keeps its temporary files. clangd writes more than 100 MB
/// for each open file and leaves it behind when it is killed or crashes, so the
/// next clangd to start deletes the folders nobody uses anymore.
pub struct TemporaryFiles {
    pub folder: PathBuf,
    /// Locked for as long as this process runs, however it ends.
    _lock: File,
}

impl TemporaryFiles {
    pub fn create() -> Result<Self> {
        Self::create_in(
            &std::env::temp_dir().join(FOLDER),
            &std::process::id().to_string(),
        )
    }

    fn create_in(parent: &Path, name: &str) -> Result<Self> {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
        delete_unused(parent);
        let lock_path = parent.join(name).with_extension("lock");
        let lock = open_lock(&lock_path)?;
        lock.try_lock()
            .with_context(|| format!("locking {}", lock_path.display()))?;
        let folder = parent.join(name);
        std::fs::create_dir_all(&folder)
            .with_context(|| format!("creating {}", folder.display()))?;
        Ok(Self {
            folder,
            _lock: lock,
        })
    }
}

fn open_lock(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

fn delete_unused(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.extension().is_none_or(|extension| extension != "lock") {
            continue;
        }
        let Ok(lock) = open_lock(&path) else {
            continue;
        };
        if lock.try_lock().is_err() {
            continue;
        }
        let folder = path.with_extension("");
        if folder.is_dir()
            && let Err(error) = std::fs::remove_dir_all(&folder)
        {
            // Its clangd may still be closing. The lock file stays, so a later
            // start tries again.
            eprintln!("wu-unreal: deleting {}: {error}", folder.display());
            continue;
        }
        drop(lock);
        if let Err(error) = std::fs::remove_file(&path) {
            eprintln!("wu-unreal: deleting {}: {error}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletes_only_folders_that_are_not_in_use() {
        let parent = tempfile::tempdir().unwrap();
        let ended = TemporaryFiles::create_in(parent.path(), "1").unwrap();
        let running = TemporaryFiles::create_in(parent.path(), "2").unwrap();
        std::fs::write(ended.folder.join("preamble-1.pch"), "left").unwrap();
        std::fs::write(running.folder.join("preamble-2.pch"), "used").unwrap();
        let ended_folder = ended.folder.clone();
        drop(ended);

        let started = TemporaryFiles::create_in(parent.path(), "3").unwrap();

        assert!(!ended_folder.exists());
        assert!(!parent.path().join("1.lock").exists());
        assert!(running.folder.join("preamble-2.pch").exists());
        assert!(started.folder.is_dir());
    }
}
