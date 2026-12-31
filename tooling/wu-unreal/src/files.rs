//! Walking project folders and working through many files at once.

use std::fs::{self, DirEntry};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// More would mostly wait for the disk, and each holds one file in memory.
const MAX_THREADS: usize = 8;

/// Adds the files below `dir` that have one of the extensions, leaving out
/// folders that Unreal generates.
pub fn collect(dir: &Path, extensions: &[&str], found: &mut Vec<PathBuf>) {
    visit(dir, extensions, &mut |entry| found.push(entry.path()));
}

pub fn visit(dir: &Path, extensions: &[&str], visitor: &mut dyn FnMut(&DirEntry)) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // Unlike `path.is_dir()`, this needs no further disk access on Windows.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() || kind.is_symlink() && path.is_dir() {
            let generated = matches!(
                entry.file_name().to_str(),
                Some(
                    "Binaries"
                        | "Intermediate"
                        | "Saved"
                        | "DerivedDataCache"
                        | "__ExternalActors__"
                        | "__ExternalObjects__"
                )
            );
            // A link to a folder around it would never end.
            let is_loop = kind.is_symlink()
                && fs::canonicalize(&path)
                    .and_then(|target| Ok(fs::canonicalize(dir)?.starts_with(target)))
                    .unwrap_or(true);
            if !generated && !is_loop {
                visit(&path, extensions, visitor);
            }
        } else if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extensions
                    .iter()
                    .any(|wanted| wanted.eq_ignore_ascii_case(extension))
            })
        {
            visitor(&entry);
        }
    }
}

/// Runs `work` on every item, keeping their order.
pub fn parallel_map<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .min(MAX_THREADS)
        .min(items.len());
    let next = AtomicUsize::new(0);
    let mut results: Vec<(usize, R)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut results = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(index) else {
                            return results;
                        };
                        results.push((index, work(item)));
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| match worker.join() {
                Ok(results) => results,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    });
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}
