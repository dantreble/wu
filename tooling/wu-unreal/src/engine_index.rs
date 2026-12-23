//! Lets clangd index the project before the engine. clangd indexes a compile
//! database in random order, so on a new project its own files would only be
//! done once the whole engine is. Setup keeps the merged engine files out of
//! the database at first, and `wu-unreal lsp`, which runs whenever clangd does,
//! adds them when the project's files are indexed.

use crate::index_scope::{normalize_dir, normalize_path};
use anyhow::{Context as _, Result};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DATABASE_FILE: &str = "compile_commands.json";
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Some files never get indexed, for example when they do not compile at all.
const STALL_TIMEOUT: Duration = Duration::from_secs(180);

fn held_back_file(project_dir: &Path) -> PathBuf {
    project_dir.join(".wu/compile-database/engine-merged.json")
}

/// Writes the project's database, holding the merged engine files back if
/// neither the project nor the engine has been indexed yet. Returns whether it did.
pub fn write_database(
    project_dir: &Path,
    mut entries: Vec<Value>,
    merged: Vec<Value>,
) -> Result<bool> {
    let held_back = held_back_file(project_dir);
    if held_back.exists() {
        fs::remove_file(&held_back).with_context(|| format!("removing {}", held_back.display()))?;
    }
    let indexed = indexed_file_names(project_dir);
    let hold_back = !merged.is_empty()
        && !merged.iter().any(|entry| is_indexed(entry, &indexed))
        && unindexed_project_files(project_dir, &entries, &indexed) > 0;
    let database = project_dir.join(DATABASE_FILE);
    if hold_back {
        write_entries(&database, &entries)?;
        write_entries(&held_back, &merged)?;
    } else {
        entries.extend(merged);
        write_entries(&database, &entries)?;
    }
    Ok(hold_back)
}

/// Adds the held back files if the project is indexed. Returns whether any
/// are still held back.
pub fn add_engine_when_ready(project_dir: &Path) -> Result<bool> {
    match remaining_project_files(project_dir)? {
        None => Ok(false),
        Some(0) => add_engine(project_dir).map(|()| false),
        Some(_) => Ok(true),
    }
}

/// Runs for as long as the language server does: `wu-unreal open` starts Wu
/// before it writes the database, so files can be held back at any time.
pub fn watch(project_dir: &Path) {
    let mut last_progress = (usize::MAX, Instant::now());
    loop {
        std::thread::sleep(POLL_INTERVAL);
        let result = remaining_project_files(project_dir).and_then(|remaining| {
            let Some(remaining) = remaining else {
                last_progress = (usize::MAX, Instant::now());
                return Ok(());
            };
            if remaining != last_progress.0 {
                last_progress = (remaining, Instant::now());
            }
            if remaining == 0 || last_progress.1.elapsed() >= STALL_TIMEOUT {
                add_engine(project_dir)?;
            }
            Ok(())
        });
        if let Err(error) = result {
            eprintln!("wu-unreal: adding engine files to the index: {error:#}");
        }
    }
}

/// `None` when nothing is held back.
fn remaining_project_files(project_dir: &Path) -> Result<Option<usize>> {
    if !held_back_file(project_dir).exists() {
        return Ok(None);
    }
    let entries = read_entries(&project_dir.join(DATABASE_FILE))?;
    let indexed = indexed_file_names(project_dir);
    Ok(Some(unindexed_project_files(
        project_dir,
        &entries,
        &indexed,
    )))
}

fn add_engine(project_dir: &Path) -> Result<()> {
    let held_back = held_back_file(project_dir);
    let database = project_dir.join(DATABASE_FILE);
    let mut entries = read_entries(&database)?;
    let present: HashSet<String> = entries.iter().filter_map(entry_file).collect();
    entries.extend(
        read_entries(&held_back)?
            .into_iter()
            .filter(|entry| entry_file(entry).is_some_and(|file| !present.contains(&file))),
    );
    write_entries(&database, &entries)?;
    fs::remove_file(&held_back).with_context(|| format!("removing {}", held_back.display()))
}

fn entry_file(entry: &Value) -> Option<String> {
    entry
        .get("file")
        .and_then(Value::as_str)
        .map(normalize_path)
}

fn unindexed_project_files(
    project_dir: &Path,
    entries: &[Value],
    indexed: &HashSet<String>,
) -> usize {
    let project_prefix = normalize_dir(&project_dir.to_string_lossy());
    entries
        .iter()
        .filter(|entry| {
            entry_file(entry)
                .is_some_and(|file| file.starts_with(&project_prefix) && Path::new(&file).exists())
                && !is_indexed(entry, indexed)
        })
        .count()
}

fn is_indexed(entry: &Value, indexed: &HashSet<String>) -> bool {
    entry_file(entry)
        .and_then(|file| file.rsplit('/').next().map(str::to_string))
        .is_some_and(|name| indexed.contains(&name))
}

/// clangd names its index files `<file name>.<hash of the path>.idx`.
fn indexed_file_names(project_dir: &Path) -> HashSet<String> {
    let Ok(directory) = fs::read_dir(project_dir.join(".cache/clangd/index")) else {
        return HashSet::new();
    };
    directory
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().to_string_lossy().into_owned();
            let (file_name, _hash) = name.strip_suffix(".idx")?.rsplit_once('.')?;
            Some(normalize_path(file_name))
        })
        .collect()
}

fn read_entries(path: &Path) -> Result<Vec<Value>> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&contents).with_context(|| format!("parsing {}", path.display()))
}

/// Replaces the file in one step, since clangd may be reading it.
fn write_entries(path: &Path, entries: &[Value]) -> Result<()> {
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, serde_json::to_string(entries)?)
        .with_context(|| format!("writing {}", temporary.display()))?;
    fs::rename(&temporary, path).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(path: &Path) -> Value {
        json!({ "file": path.to_string_lossy(), "directory": "/", "command": "cl.exe" })
    }

    #[test]
    fn adds_the_engine_once_the_project_is_indexed() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("Game");
        let index = project.join(".cache/clangd/index");
        fs::create_dir_all(&index).unwrap();
        fs::create_dir_all(project.join(".wu/compile-database/engine")).unwrap();
        let sources = [project.join("A.cpp"), project.join("B.cpp")];
        for source in &sources {
            fs::write(source, "").unwrap();
        }
        let mut entries: Vec<Value> = sources.iter().map(|source| entry(source)).collect();
        entries.push(entry(&project.join("NeverGenerated.gen.cpp")));
        // Opening an engine file needs its flags right away.
        entries.push(entry(&dir.path().join("UE/Engine/Actor.cpp")));
        let merged = project.join(".wu/compile-database/engine/Module.Engine.1.cpp");
        fs::write(&merged, "").unwrap();
        let count = || read_entries(&project.join(DATABASE_FILE)).unwrap().len();

        assert!(write_database(&project, entries.clone(), vec![entry(&merged)]).unwrap());
        assert_eq!(count(), 4);
        fs::write(index.join("A.cpp.0123456789ABCDEF.idx"), "").unwrap();
        assert!(add_engine_when_ready(&project).unwrap());
        assert_eq!(count(), 4, "B.cpp is not indexed yet");

        fs::write(index.join("B.cpp.0123456789ABCDEF.idx"), "").unwrap();
        assert!(!add_engine_when_ready(&project).unwrap());
        assert_eq!(count(), 5);
        assert!(!add_engine_when_ready(&project).unwrap());
        assert_eq!(count(), 5);

        // A new source file must not take a started engine index away.
        fs::write(index.join("Module.Engine.1.cpp.0123456789ABCDEF.idx"), "").unwrap();
        fs::write(project.join("C.cpp"), "").unwrap();
        entries.push(entry(&project.join("C.cpp")));
        assert!(!write_database(&project, entries, vec![entry(&merged)]).unwrap());
        assert_eq!(count(), 6);
    }
}
