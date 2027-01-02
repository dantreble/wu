//! wu's own index of Unreal code. It reads files as text, so a whole engine
//! takes about as long to index as to read, where clangd has to compile every
//! file. The price is that some answers are inferred rather than known.

pub mod resolver;
pub mod scanner;
pub mod shaders;
mod store;

use anyhow::{Context as _, Result};
use resolver::{Document, Resolver, Target};
use scanner::{FileSymbols, Symbol, scan};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use store::{Builder, FileStamp, Segment};

const EXTENSIONS: &[&str] = &[
    "h", "hh", "hpp", "hxx", "inl", "ipp", "c", "cc", "cpp", "cxx",
];
/// Build output, and libraries whose code Unreal users rarely open.
const SKIPPED_FOLDERS: &[&str] = &[
    "binaries",
    "content",
    "deriveddatacache",
    "intermediate",
    "node_modules",
    "saved",
    "thirdparty",
];
const LARGEST_FILE: u64 = 32 * 1024 * 1024;
/// Beyond this many changed files, a new index is written instead of keeping
/// the changes in memory.
const LARGEST_OVERLAY: usize = 1000;

/// The letters Unreal puts before the names of types.
const TYPE_LETTERS: &[u8] = b"AEFISTU";
/// Whether a type letter was left out, then the name's length, then the name.
type TypeMatch = (bool, usize, String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub path: Arc<str>,
    pub symbol: Symbol,
}

/// The index of one engine or one project.
pub struct Index {
    folders: Vec<PathBuf>,
    /// Where its files are kept; their names start with `name`.
    directory: PathBuf,
    name: String,
    base: Option<Segment>,
    base_files: HashMap<String, usize>,
    /// Files in `base` that have changed or gone.
    replaced: HashSet<usize>,
    changed: HashMap<String, (FileStamp, FileSymbols)>,
    overlay: Option<Segment>,
}

impl Index {
    /// Opens the saved index, if there is one, without checking for changes.
    pub fn open(folders: Vec<PathBuf>, directory: PathBuf, name: String) -> Self {
        let mut index = Self {
            folders,
            directory,
            name,
            base: None,
            base_files: HashMap::new(),
            replaced: HashSet::new(),
            changed: HashMap::new(),
            overlay: None,
        };
        if let Some(segment) = index
            .saved_files()
            .into_iter()
            .rev()
            .find_map(|(_, path)| Segment::open(&path).ok())
        {
            index.set_base(segment);
        }
        index
    }

    /// An index of files that were just read, which is not saved.
    fn in_memory(folders: Vec<PathBuf>, files: Vec<(FileStamp, FileSymbols)>) -> Self {
        Self {
            folders,
            directory: PathBuf::new(),
            name: String::new(),
            base: None,
            base_files: HashMap::new(),
            replaced: HashSet::new(),
            changed: files
                .into_iter()
                .map(|(stamp, symbols)| (file_key(&stamp.path), (stamp, symbols)))
                .collect(),
            overlay: None,
        }
    }

    fn set_base(&mut self, segment: Segment) {
        self.base_files = (0..segment.file_count())
            .map(|file| (file_key(segment.path(file)), file))
            .collect();
        self.base = Some(segment);
        self.replaced.clear();
        self.changed.clear();
        self.overlay = None;
    }

    /// Saved versions, oldest first. Windows cannot replace a file that another
    /// window has mapped, so each version gets its own name.
    fn saved_files(&self) -> Vec<(u128, PathBuf)> {
        let prefix = format!("{}-", self.name);
        let mut files: Vec<(u128, PathBuf)> = fs::read_dir(&self.directory)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let version = name.strip_prefix(&prefix)?.strip_suffix(".wuindex")?;
                Some((version.parse().ok()?, entry.path()))
            })
            .collect();
        files.sort();
        files
    }

    /// When the index was last written, or `None` if there is none to use.
    pub fn saved_at(&self) -> Option<SystemTime> {
        self.base.as_ref()?;
        let (version, _) = self.saved_files().pop()?;
        UNIX_EPOCH.checked_add(Duration::from_millis(version.try_into().ok()?))
    }

    pub fn contains(&self, path: &str) -> bool {
        self.folders.iter().any(|folder| {
            let folder = normalize(folder);
            is_under(path, &folder)
                && path
                    .get(folder.len()..)
                    .and_then(|path| path.rsplit_once('/'))
                    .is_none_or(|(parents, _)| !parents.split('/').any(is_skipped_folder))
        })
    }

    /// Makes one file's entry match `contents`, or drops it when `None`.
    pub fn update_file(&mut self, path: &str, contents: Option<&[u8]>) {
        let symbols = contents.map(scan);
        let stamp = FileStamp {
            path: path.to_string(),
            size: contents.map_or(0, |contents| contents.len() as u64),
            modified: 0,
        };
        self.replace_file(stamp, symbols);
    }

    fn replace_file(&mut self, stamp: FileStamp, symbols: Option<FileSymbols>) {
        let key = file_key(&stamp.path);
        if let Some(file) = self.base_files.get(&key) {
            self.replaced.insert(*file);
        }
        match symbols {
            Some(symbols) => {
                self.changed.insert(key, (stamp, symbols));
            }
            None => {
                self.changed.remove(&key);
            }
        }
        self.overlay = None;
    }

    /// Reads from disk what changed since the index was saved. The work happens
    /// in [`Refresh::run`], so that queries can go on using the old version.
    pub fn start_refresh(&self) -> Refresh {
        Refresh {
            folders: self.folders.clone(),
            directory: self.directory.clone(),
            name: self.name.clone(),
            known: self
                .base
                .as_ref()
                .map(|base| {
                    (0..base.file_count())
                        .map(|file| base.stamp(file))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    pub fn finish_refresh(&mut self, refreshed: Refreshed) -> Result<()> {
        match refreshed {
            Refreshed::Rebuilt(path) => {
                self.set_base(Segment::open(&path)?);
                for (_, old) in self.saved_files() {
                    if old != path {
                        // Fails on Windows while another window uses it; the
                        // next rebuild tries again.
                        fs::remove_file(old).ok();
                    }
                }
            }
            Refreshed::Changed { changed, removed } => {
                self.replaced.clear();
                self.changed.clear();
                self.overlay = None;
                for path in removed
                    .iter()
                    .chain(changed.iter().map(|(stamp, _)| &stamp.path))
                {
                    if let Some(file) = self.base_files.get(&file_key(path)) {
                        self.replaced.insert(*file);
                    }
                }
                self.changed = changed
                    .into_iter()
                    .map(|(stamp, symbols)| (file_key(&stamp.path), (stamp, symbols)))
                    .collect();
            }
        }
        Ok(())
    }

    /// Indexes the changed files kept in memory. Call before a query.
    pub fn prepare(&mut self) -> Result<()> {
        if self.overlay.is_some() || self.changed.is_empty() {
            return Ok(());
        }
        let mut entries: Vec<&(FileStamp, FileSymbols)> = self.changed.values().collect();
        entries.sort_by(|left, right| left.0.path.cmp(&right.0.path));
        let mut builder = Builder::new(entries.iter().map(|entry| entry.0.clone()).collect());
        for (file, (_, symbols)) in entries.into_iter().enumerate() {
            builder.add(file, symbols);
        }
        self.overlay = Some(Segment::in_memory(builder)?);
        Ok(())
    }

    fn segments(&self) -> impl Iterator<Item = (&Segment, Option<&HashSet<usize>>)> {
        self.base
            .iter()
            .map(|base| (base, Some(&self.replaced)))
            .chain(self.overlay.iter().map(|overlay| (overlay, None)))
    }

    pub fn symbols_named(&self, name: &str) -> Vec<Found> {
        let mut found = Vec::new();
        for (segment, replaced) in self.segments() {
            for symbol in segment.symbols_named(name) {
                let file = segment.symbol_file(symbol);
                if replaced.is_none_or(|replaced| !replaced.contains(&file)) {
                    found.push(Found {
                        path: segment.path(file).into(),
                        symbol: segment.symbol(symbol),
                    });
                }
            }
        }
        found
    }

    /// Symbols that have all of the scanner's `flags`.
    pub fn symbols_flagged(&self, flags: u8) -> Vec<Found> {
        let mut found = Vec::new();
        for (segment, replaced) in self.segments() {
            for symbol in 0..segment.symbol_count() {
                if segment.symbol_flags(symbol) & flags != flags {
                    continue;
                }
                let file = segment.symbol_file(symbol);
                if replaced.is_none_or(|replaced| !replaced.contains(&file)) {
                    found.push(Found {
                        path: segment.path(file).into(),
                        symbol: segment.symbol(symbol),
                    });
                }
            }
        }
        found
    }

    pub fn files_mentioning(&self, identifier: &str) -> Vec<String> {
        let mut files = Vec::new();
        for (segment, replaced) in self.segments() {
            files.extend(
                segment
                    .files_mentioning(identifier)
                    .into_iter()
                    .filter(|file| replaced.is_none_or(|replaced| !replaced.contains(file)))
                    .map(|file| segment.path(file).to_string()),
            );
        }
        files
    }

    fn files_ending_with(&self, end: &str) -> Vec<String> {
        let end = end.as_bytes();
        let mut files = Vec::new();
        for (segment, replaced) in self.segments() {
            for file in 0..segment.file_count() {
                let path = segment.path(file);
                let is_match = path.len().checked_sub(end.len()).is_some_and(|start| {
                    let bytes = path.as_bytes();
                    bytes[start..].eq_ignore_ascii_case(end)
                        && start
                            .checked_sub(1)
                            .is_some_and(|slash| bytes[slash] == b'/')
                });
                if is_match && replaced.is_none_or(|replaced| !replaced.contains(&file)) {
                    files.push(path.to_string());
                }
            }
        }
        files
    }

    /// Symbols whose name matches `query`, best first.
    pub fn search(&self, query: &str, limit: usize) -> Vec<(i32, Found)> {
        let lowercase = query.to_ascii_lowercase();
        let mut found = Vec::new();
        for (segment, replaced) in self.segments() {
            let mut matches: Vec<(i32, usize)> = (0..segment.name_count())
                .filter_map(|index| {
                    let score = match_score(segment.name(index), lowercase.as_bytes())?;
                    Some((score, index))
                })
                .collect();
            matches.sort_unstable_by_key(|(score, index)| (-score, *index));
            let mut added = 0;
            for (score, index) in matches {
                if added >= limit {
                    break;
                }
                for symbol in segment.symbols_of_name(index) {
                    let file = segment.symbol_file(symbol);
                    if replaced.is_some_and(|replaced| replaced.contains(&file)) {
                        continue;
                    }
                    let symbol = segment.symbol(symbol);
                    // A definition elsewhere stands for its declaration.
                    let score = score * 4
                        + i32::from(symbol.kind.is_record()) * 2
                        + i32::from(symbol.flags & scanner::DEFINITION != 0);
                    found.push((
                        score,
                        Found {
                            path: segment.path(file).into(),
                            symbol,
                        },
                    ));
                    added += 1;
                    if added >= limit * 4 {
                        break;
                    }
                }
            }
        }
        found.sort_by_key(|(score, _)| -score);
        found.truncate(limit);
        found
    }

    /// Types outside any class or namespace whose name starts with `prefix` in
    /// any case, with or without Unreal's type letter. Names are sorted, so this
    /// reads few of them and can run on every key press.
    fn types_starting_with(&self, prefix: &str) -> Vec<(TypeMatch, Found)> {
        let mut starts = HashSet::new();
        let Some((first, second)) = prefix
            .as_bytes()
            .split_first()
            .and_then(|(first, rest)| Some((*first, *rest.first()?)))
        else {
            return Vec::new();
        };
        for second in [second.to_ascii_lowercase(), second.to_ascii_uppercase()] {
            for first in [first.to_ascii_lowercase(), first.to_ascii_uppercase()] {
                starts.insert(vec![first, second]);
            }
            for letter in TYPE_LETTERS {
                starts.insert(vec![*letter, first.to_ascii_uppercase(), second]);
            }
        }
        let matches = |name: &str| {
            let starts_with = |name: Option<&[u8]>| {
                name.is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
            };
            let bytes = name.as_bytes();
            if starts_with(bytes.get(..prefix.len())) {
                Some(false)
            } else if TYPE_LETTERS.contains(&bytes[0])
                && starts_with(bytes.get(1..prefix.len() + 1))
            {
                Some(true)
            } else {
                None
            }
        };
        let mut found = Vec::new();
        for (segment, replaced) in self.segments() {
            let mut names: Vec<usize> = starts
                .iter()
                .flat_map(|start| segment.names_starting_with(start))
                .collect();
            names.sort_unstable();
            names.dedup();
            for index in names {
                let name = segment.name(index);
                let Some(has_letter) = matches(name) else {
                    continue;
                };
                for symbol in segment.symbols_of_name(index) {
                    let file = segment.symbol_file(symbol);
                    if !segment.symbol_kind(symbol).is_type()
                        || replaced.is_some_and(|replaced| replaced.contains(&file))
                    {
                        continue;
                    }
                    let symbol = segment.symbol(symbol);
                    let is_defined = symbol.kind == scanner::SymbolKind::Alias
                        || symbol.flags & scanner::DEFINITION != 0;
                    if symbol.container.is_empty() && is_defined {
                        found.push((
                            (has_letter, name.len(), name.to_string()),
                            Found {
                                path: segment.path(file).into(),
                                symbol,
                            },
                        ));
                    }
                }
            }
        }
        found
    }

    pub fn statistics(&self) -> Statistics {
        let base = self.base.as_ref();
        Statistics {
            files: base.map_or(0, Segment::file_count),
            symbols: base.map_or(0, Segment::symbol_count),
            names: base.map_or(0, Segment::name_count),
            changed_files: self.changed.len(),
            bytes_on_disk: self
                .saved_files()
                .last()
                .and_then(|(_, path)| fs::metadata(path).ok())
                .map_or(0, |metadata| metadata.len()),
        }
    }
}

#[derive(Debug)]
pub struct Statistics {
    pub files: usize,
    pub symbols: usize,
    pub names: usize,
    pub changed_files: usize,
    pub bytes_on_disk: u64,
}

/// Scores a name against a lowercase query typed in any case, or `None`. Letters
/// must appear in order; matches at the start of words count for more.
fn match_score(name: &str, query: &[u8]) -> Option<i32> {
    let name = name.as_bytes();
    if query.is_empty() || name.len() < query.len() {
        return None;
    }
    let mut query_index = 0;
    let mut score = 0;
    let mut previous_match = None;
    for (index, byte) in name.iter().enumerate() {
        if query_index == query.len() {
            break;
        }
        if byte.to_ascii_lowercase() != query[query_index] {
            continue;
        }
        let starts_word = index == 0
            || name[index - 1] == b'_'
            || (byte.is_ascii_uppercase() && !name[index - 1].is_ascii_uppercase())
            // The class name after Unreal's type prefix: `AActor`.
            || (index == 1 && byte.is_ascii_uppercase());
        score += match (
            previous_match == index.checked_sub(1) && index > 0,
            starts_word,
        ) {
            (true, _) => 8,
            (false, true) => 6,
            (false, false) => 0,
        };
        if query_index == 0 && index <= 1 {
            score += 10;
        }
        previous_match = Some(index);
        query_index += 1;
    }
    if query_index < query.len() {
        return None;
    }
    let is_whole = |name: &[u8]| name.eq_ignore_ascii_case(query);
    if is_whole(name) || is_whole(&name[1..]) {
        score += 100;
    }
    // Letters scattered over a long name are noise.
    if score < query.len() as i32 * 4 {
        return None;
    }
    Some(score - (name.len() - query.len()).min(40) as i32 / 2)
}

/// The work of bringing an index up to date, apart from the index itself.
pub struct Refresh {
    folders: Vec<PathBuf>,
    directory: PathBuf,
    name: String,
    known: Vec<FileStamp>,
}

pub enum Refreshed {
    Rebuilt(PathBuf),
    Changed {
        changed: Vec<(FileStamp, FileSymbols)>,
        removed: Vec<String>,
    },
}

impl Refresh {
    /// `progress` gets the number of files read and the total.
    pub fn run(self, force: bool, progress: &(dyn Fn(usize, usize) + Sync)) -> Result<Refreshed> {
        let files = list_files(&self.folders, is_source_file);
        let known: HashMap<&str, &FileStamp> = self
            .known
            .iter()
            .map(|stamp| (stamp.path.as_str(), stamp))
            .collect();
        let changed: Vec<FileStamp> = files
            .iter()
            .filter(|stamp| known.get(stamp.path.as_str()) != Some(stamp))
            .cloned()
            .collect();
        let present: HashSet<&str> = files.iter().map(|stamp| stamp.path.as_str()).collect();
        let removed: Vec<String> = self
            .known
            .iter()
            .filter(|stamp| !present.contains(stamp.path.as_str()))
            .map(|stamp| stamp.path.clone())
            .collect();
        drop(present);

        if !force && !self.known.is_empty() && changed.len() + removed.len() <= LARGEST_OVERLAY {
            let mut results = Vec::new();
            scan_files(&changed, progress, |file, symbols| {
                results.push((changed[file].clone(), symbols));
            });
            return Ok(Refreshed::Changed {
                changed: results,
                removed,
            });
        }

        let mut builder = Builder::new(files.clone());
        scan_files(&files, progress, |file, symbols| {
            builder.add(file, &symbols);
        });
        fs::create_dir_all(&self.directory)
            .with_context(|| format!("creating {}", self.directory.display()))?;
        let version = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        let path = self
            .directory
            .join(format!("{}-{version}.wuindex", self.name));
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        let written = fs::File::create(&temporary)
            .map_err(anyhow::Error::from)
            .and_then(|file| builder.write(&mut BufWriter::with_capacity(1 << 20, file)));
        if let Err(error) = written {
            fs::remove_file(&temporary).ok();
            return Err(error).with_context(|| format!("writing {}", temporary.display()));
        }
        fs::rename(&temporary, &path).with_context(|| format!("writing {}", path.display()))?;
        Ok(Refreshed::Rebuilt(path))
    }
}

fn worker_count() -> usize {
    // Leaves a core for the editor.
    std::thread::available_parallelism().map_or(1, |count| count.get().saturating_sub(1).max(1))
}

fn scan_files(
    files: &[FileStamp],
    progress: &(dyn Fn(usize, usize) + Sync),
    mut receive: impl FnMut(usize, FileSymbols),
) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        // Bounded, so results do not pile up while the receiver is behind.
        let (sender, receiver) = mpsc::sync_channel(64);
        for _ in 0..worker_count().min(files.len()) {
            let sender = sender.clone();
            let next = &next;
            scope.spawn(move || {
                while let Some((index, file)) = {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    files.get(index).map(|file| (index, file))
                } {
                    // Deleted since it was listed, or locked by another program.
                    let Ok(contents) = read_source(Path::new(&file.path)) else {
                        continue;
                    };
                    let mut symbols = scan(&contents);
                    symbols.bodies = Vec::new();
                    if sender.send((index, symbols)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(sender);
        for (done, (index, symbols)) in receiver.iter().enumerate() {
            receive(index, symbols);
            if done % 256 == 0 {
                progress(done, files.len());
            }
        }
    });
}

/// A few of Unreal's files are UTF-16.
pub fn read_source(path: &Path) -> std::io::Result<Vec<u8>> {
    let bytes = fs::read(path)?;
    let decode = |read: fn([u8; 2]) -> u16| {
        let units = bytes[2..]
            .chunks_exact(2)
            .map(|pair| read([pair[0], pair[1]]));
        char::decode_utf16(units)
            .map(|character| character.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect::<String>()
            .into_bytes()
    };
    Ok(match bytes.get(..2) {
        Some([0xff, 0xfe]) => decode(u16::from_le_bytes),
        Some([0xfe, 0xff]) => decode(u16::from_be_bytes),
        _ => bytes,
    })
}

/// Every wanted file under the folders, sorted by path.
fn list_files(folders: &[PathBuf], is_wanted: fn(&str) -> bool) -> Vec<FileStamp> {
    struct Queue {
        folders: Vec<PathBuf>,
        busy: usize,
    }
    let queue = Mutex::new(Queue {
        folders: folders.to_vec(),
        busy: 0,
    });
    let changed = Condvar::new();
    let files = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..worker_count().max(4) {
            scope.spawn(|| {
                let mut found = Vec::new();
                let mut state = queue.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    let Some(folder) = state.folders.pop() else {
                        if state.busy == 0 {
                            break;
                        }
                        state = changed.wait(state).unwrap_or_else(PoisonError::into_inner);
                        continue;
                    };
                    state.busy += 1;
                    drop(state);
                    let mut subfolders = Vec::new();
                    list_folder(&folder, is_wanted, &mut subfolders, &mut found);
                    state = queue.lock().unwrap_or_else(PoisonError::into_inner);
                    state.folders.append(&mut subfolders);
                    state.busy -= 1;
                    changed.notify_all();
                }
                drop(state);
                files
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .append(&mut found);
            });
        }
    });
    let mut files = files.into_inner().unwrap_or_else(PoisonError::into_inner);
    files.sort_unstable_by(|left: &FileStamp, right| left.path.cmp(&right.path));
    files.dedup_by(|left, right| left.path == right.path);
    files
}

fn list_folder(
    folder: &Path,
    is_wanted: fn(&str) -> bool,
    subfolders: &mut Vec<PathBuf>,
    files: &mut Vec<FileStamp>,
) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if file_type.is_dir() {
            if !is_skipped_folder(&name) {
                subfolders.push(entry.path());
            }
        } else if is_wanted(&normalize(&entry.path()))
            && let Ok(metadata) = entry.metadata()
            && metadata.is_file()
            && metadata.len() <= LARGEST_FILE
        {
            files.push(FileStamp {
                path: normalize(&entry.path()),
                size: metadata.len(),
                modified: metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |duration| duration.as_nanos() as u64),
            });
        }
    }
}

fn is_skipped_folder(name: &str) -> bool {
    name.starts_with('.') || SKIPPED_FOLDERS.contains(&name.to_ascii_lowercase().as_str())
}

pub fn is_source_file(name: &str) -> bool {
    let lowercase = name.to_ascii_lowercase();
    // UnrealHeaderTool repeats every reflected name in these.
    if lowercase.ends_with(".gen.cpp") || lowercase.ends_with(".generated.h") {
        return false;
    }
    name.rsplit_once('.').is_some_and(|(_, extension)| {
        EXTENSIONS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(extension))
    })
}

/// Forward slashes, with an uppercase drive letter, as wu's URIs decode to.
pub fn normalize(path: &Path) -> String {
    let text = path.to_string_lossy();
    if !cfg!(windows) {
        return text.into_owned();
    }
    let mut text = text.replace('\\', "/");
    if text.as_bytes().get(1) == Some(&b':') {
        text[..1].make_ascii_uppercase();
    }
    text
}

/// Windows opens a file under any casing of its name.
pub fn file_key(path: &str) -> String {
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path.to_string()
    }
}

pub fn is_under(path: &str, folder: &str) -> bool {
    let folder = folder.trim_end_matches('/');
    path.len() > folder.len()
        && path.as_bytes()[folder.len()] == b'/'
        && path.get(..folder.len()).is_some_and(|start| {
            if cfg!(windows) {
                start.eq_ignore_ascii_case(folder)
            } else {
                start == folder
            }
        })
}

/// The indexes for one window: the project's, and the engine's, which every
/// project on that engine shares.
#[derive(Default)]
pub struct CodeIndex {
    pub indexes: Vec<Index>,
}

impl CodeIndex {
    pub fn prepare(&mut self) -> Result<()> {
        self.indexes.iter_mut().try_for_each(Index::prepare)
    }

    /// Uses `contents` for a file being edited, or drops the file when `None`.
    pub fn update_file(&mut self, path: &str, contents: Option<&[u8]>) {
        if let Some(index) = self.indexes.iter_mut().find(|index| index.contains(path)) {
            index.update_file(path, contents);
        }
    }

    pub fn symbols_named(&self, name: &str) -> Vec<Found> {
        self.indexes
            .iter()
            .flat_map(|index| index.symbols_named(name))
            .collect()
    }

    /// Files whose path ends with `/end`, in any case.
    pub fn files_ending_with(&self, end: &str) -> Vec<String> {
        self.indexes
            .iter()
            .flat_map(|index| index.files_ending_with(end))
            .collect()
    }

    pub fn files_mentioning(&self, identifier: &str) -> Vec<String> {
        self.indexes
            .iter()
            .flat_map(|index| index.files_mentioning(identifier))
            .collect()
    }

    /// The shortest `limit` matches, and whether there are more.
    pub fn types_starting_with(&self, prefix: &str, limit: usize) -> (Vec<Found>, bool) {
        let mut found: Vec<(TypeMatch, Found)> = self
            .indexes
            .iter()
            .flat_map(|index| index.types_starting_with(prefix))
            .collect();
        found.sort_by(|(left, _), (right, _)| left.cmp(right));
        let is_cut_short = found.len() > limit;
        found.truncate(limit);
        (
            found.into_iter().map(|(_, found)| found).collect(),
            is_cut_short,
        )
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<Found> {
        let mut found: Vec<(i32, Found)> = self
            .indexes
            .iter()
            .flat_map(|index| index.search(query, limit))
            .collect();
        found.sort_by_key(|(score, _)| -score);
        found.truncate(limit);
        found.into_iter().map(|(_, found)| found).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Reference {
    pub path: Arc<str>,
    pub line: u32,
    pub column: u32,
    pub length: u32,
    /// False when the name matches but its owner could not be worked out.
    pub is_certain: bool,
}

impl CodeIndex {
    /// Every use of the symbol or local variable at `token`, declarations included.
    pub fn references(&self, document: &Document, token: usize) -> Vec<Reference> {
        let Some(name) = document
            .token(token)
            .map(|token| token.text(&document.source))
        else {
            return Vec::new();
        };
        let resolver = Resolver::new(self);
        let target = match resolver.resolve(document, token) {
            Some(Target::Symbols(found)) => found,
            Some(Target::Local(declaration)) => {
                return resolver
                    .local_references(document, declaration)
                    .into_iter()
                    .filter_map(|token| reference(document, token, true))
                    .collect();
            }
            None => return Vec::new(),
        };
        self.references_to(document, name, &target)
    }

    /// Every use of `name` as one of `target`. `document` is read as given, and
    /// other files as they are on disk.
    pub fn references_to(
        &self,
        document: &Document,
        name: &str,
        target: &[Found],
    ) -> Vec<Reference> {
        let files = self.files_mentioning(name);
        let next = AtomicUsize::new(0);
        let references = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..worker_count().min(files.len()) {
                scope.spawn(|| {
                    let resolver = Resolver::new(self);
                    let mut found = Vec::new();
                    while let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let other;
                        let searched = if **path == *document.path {
                            document
                        } else if let Ok(source) = read_source(Path::new(path)) {
                            other = Document::new(path.as_str().into(), source);
                            &other
                        } else {
                            continue;
                        };
                        found.extend(
                            resolver
                                .references(searched, name, target)
                                .into_iter()
                                .filter_map(|(token, certain)| reference(searched, token, certain)),
                        );
                    }
                    references
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .append(&mut found);
                });
            }
        });
        let mut references = references
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        references.sort();
        references.dedup();
        references
    }
}

fn reference(document: &Document, token: usize, is_certain: bool) -> Option<Reference> {
    let token = document.token(token)?;
    Some(Reference {
        path: document.path.clone(),
        line: token.line,
        column: scanner::column_at(&document.source, token.start),
        length: (token.end - token.start) as u32,
        is_certain,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_index::resolver::{Resolver, TypeScope};

    const HEADER: &str = "
        class UWeapon : public UObject {
        public:
            void Fire(int32 Rounds);
            UFUNCTION(Server) void ServerReload();
            float GetDamage() const;
            float Damage;
        };
        class AShooter : public AActor {
            TObjectPtr<UWeapon> Weapon;
            TArray<TObjectPtr<UWeapon>> Spares;
            virtual void Tick(float DeltaTime);
        };
        class UOther { void Fire(int32 Rounds); };
    ";
    const SOURCE: &str = "
        void UWeapon::Fire(int32 Rounds) { Damage += GetDamage(); }
        void UWeapon::ServerReload_Implementation() {}
        void AShooter::Tick(float DeltaTime) {
            Super::Tick(DeltaTime);
            Weapon->Fire(1);
            for (UWeapon* Spare : Spares) { Spare->Fire(2); }
            if (auto* Found = Cast<UWeapon>(GetOwner())) { Found->ServerReload(); }
            Spares[0]->Damage = DeltaTime;
        }
        void UOther::Fire(int32 Rounds) {}
    ";

    fn fixture(directory: &Path) -> CodeIndex {
        let source = directory.join("Source");
        fs::create_dir_all(source.join("Intermediate")).unwrap();
        fs::write(source.join("Weapon.h"), HEADER).unwrap();
        fs::write(source.join("Weapon.cpp"), SOURCE).unwrap();
        fs::write(source.join("Intermediate/Hidden.h"), "class UHidden {};").unwrap();
        let mut index = Index::open(vec![source], directory.join("index"), "test".into());
        refresh(&mut index);
        CodeIndex {
            indexes: vec![index],
        }
    }

    fn refresh(index: &mut Index) {
        let refreshed = index.start_refresh().run(false, &|_, _| {}).unwrap();
        index.finish_refresh(refreshed).unwrap();
        index.prepare().unwrap();
    }

    /// The document, and the token at `|` in `context`, which is found in it.
    fn at(directory: &Path, context: &str) -> (Document, usize) {
        let path = normalize(&directory.join("Source/Weapon.cpp"));
        let offset = context.find('|').unwrap();
        let offset = SOURCE.find(&context.replace('|', "")).unwrap() + offset;
        let document = Document::new(path.as_str().into(), SOURCE.into());
        let token = document.token_at(offset).unwrap();
        (document, token)
    }

    fn definition(index: &CodeIndex, directory: &Path, context: &str) -> Vec<String> {
        let (document, token) = at(directory, context);
        match Resolver::new(index).definitions(&document, token) {
            Some(Target::Symbols(found)) => found
                .iter()
                .map(|found| {
                    let file = found.path.rsplit('/').next().unwrap_or("");
                    format!("{file} {}::{}", found.symbol.container, found.symbol.name)
                })
                .collect(),
            Some(Target::Local(_)) => vec!["local".into()],
            None => Vec::new(),
        }
    }

    #[test]
    fn finds_definitions_through_types() {
        let directory = tempfile::tempdir().unwrap();
        let index = fixture(directory.path());
        for (context, expected) in [
            ("Weapon->|Fire(1)", "Weapon.cpp UWeapon::Fire"),
            ("Spare->|Fire(2)", "Weapon.cpp UWeapon::Fire"),
            ("|Weapon->Fire(1)", "Weapon.h AShooter::Weapon"),
            ("Spares[0]->|Damage", "Weapon.h UWeapon::Damage"),
            (
                "Found->|ServerReload()",
                "Weapon.cpp UWeapon::ServerReload_Implementation",
            ),
            // From a definition, to its declaration.
            ("UOther::|Fire", "Weapon.h UOther::Fire"),
            ("= |DeltaTime", "local"),
        ] {
            assert_eq!(
                definition(&index, directory.path(), context),
                [expected],
                "{context}"
            );
        }
        // Its base is not indexed, so there is nothing to find.
        assert!(definition(&index, directory.path(), "Super::|Tick").is_empty());
        assert!(index.symbols_named("UHidden").is_empty());
    }

    #[test]
    fn knows_where_a_type_needs_its_scope() {
        let directory = tempfile::tempdir().unwrap();
        let source = "namespace Chaos { struct FOnly {}; struct FBoth {}; }\n\
                      namespace uLang { template<typename T> using TSet = TSetG<T>; }\n\
                      struct FBoth {};\n\
                      class AFoo { enum class EState { On }; struct FTwice {}; };\n\
                      class ABar : public AFoo { void F(); };\n\
                      struct FOther { struct FTwice {}; };\n\
                      template<typename T> struct TBag { struct FItem {}; };\n\
                      void Free() { int Here; }\n\
                      void ABar::F() { int There; }\n";
        let path = directory.path().join("Source/Scope.cpp");
        let mut index = fixture(directory.path());
        fs::write(&path, source).unwrap();
        refresh(&mut index.indexes[0]);
        let resolver = Resolver::new(&index);
        let document = Document::new(normalize(&path).into(), source.as_bytes().to_vec());
        let scope_with = |place: &str, name: &str, definitions: &[(String, u32)]| {
            resolver.scope_of_type(&document, source.find(place).unwrap(), name, definitions)
        };
        let scope = |place: &str, name: &str| scope_with(place, name, &[]);
        let scope_of_line =
            |name: &str, line: u32| scope_with("Here", name, &[(document.path.to_string(), line)]);
        let inside = |container: &str| TypeScope::Inside(container.to_string());
        assert_eq!(scope_of_line("FOnly", 0), inside("Chaos"));
        assert_eq!(scope_of_line("FBoth", 0), inside("Chaos"));
        assert_eq!(scope_of_line("FBoth", 2), TypeScope::Visible);
        assert_eq!(scope("Here", "FBoth"), TypeScope::Visible);
        assert_eq!(scope("Here", "FUnknown"), TypeScope::Visible);
        assert_eq!(scope_of_line("EState", 3), inside("AFoo"));
        assert_eq!(scope("There", "EState"), TypeScope::Visible);
        assert_eq!(scope_of_line("FTwice", 3), inside("AFoo"));
        assert_eq!(scope("There", "FTwice"), TypeScope::Visible);
        assert_eq!(scope_of_line("FItem", 6), TypeScope::Unclear);
        // The engine's own `TSet` gets its name from a macro.
        assert_eq!(scope_of_line("TSet", 20), TypeScope::Visible);
    }

    #[test]
    fn finds_references_to_one_class_only() {
        let directory = tempfile::tempdir().unwrap();
        let index = fixture(directory.path());
        let (document, token) = at(directory.path(), "Weapon->|Fire(1)");
        let references = index.references(&document, token);
        assert_eq!(references.len(), 4, "{references:?}");
        assert!(references.iter().all(|reference| reference.is_certain));
        let (document, token) = at(directory.path(), "= |DeltaTime");
        assert_eq!(index.references(&document, token).len(), 3);
    }

    #[test]
    fn notices_changes_and_reopens() {
        let directory = tempfile::tempdir().unwrap();
        let mut code = fixture(directory.path());
        let header = directory.path().join("Source/Weapon.h");
        fs::write(&header, "class URenamed {};").unwrap();
        fs::write(directory.path().join("Source/New.h"), "class UAdded {};").unwrap();

        let folders = code.indexes[0].folders.clone();
        let mut index = Index::open(folders, directory.path().join("index"), "test".into());
        assert_eq!(index.symbols_named("UOther").len(), 1, "saved index");
        refresh(&mut index);
        assert!(index.symbols_named("UOther").is_empty());
        assert_eq!(index.symbols_named("URenamed").len(), 1);
        assert_eq!(index.symbols_named("UAdded").len(), 1);
        assert!(
            index
                .search("renamed", 5)
                .iter()
                .any(|(_, found)| found.symbol.name == "URenamed")
        );

        // Unsaved text, then a deleted file.
        code.update_file(&normalize(&header), Some(b"class UDraft {};"));
        code.prepare().unwrap();
        assert_eq!(code.symbols_named("UDraft").len(), 1);
        assert!(code.symbols_named("AShooter").is_empty());
        code.update_file(&normalize(&header), None);
        code.prepare().unwrap();
        assert!(code.symbols_named("UDraft").is_empty());
    }

    #[test]
    fn finds_the_function_a_property_names() {
        let directory = tempfile::tempdir().unwrap();
        let source = "class UGun : public UObject {\n\
            UPROPERTY(ReplicatedUsing = OnRep_Ammo) int32 Ammo;\n\
            UFUNCTION() void OnRep_Ammo();\n};\n\
            class UOther { UFUNCTION() void OnRep_Ammo(); };";
        let header = directory.path().join("Gun.h");
        fs::write(&header, source).unwrap();
        let mut index = Index::open(
            vec![directory.path().to_path_buf()],
            directory.path().join("index"),
            "test".into(),
        );
        refresh(&mut index);
        let index = CodeIndex {
            indexes: vec![index],
        };
        let document = Document::new(normalize(&header).as_str().into(), source.into());
        let token = document.token_at(source.find("OnRep").unwrap()).unwrap();
        let found = index.references(&document, token);
        let lines: Vec<_> = found
            .iter()
            .filter(|found| found.is_certain)
            .map(|found| found.line)
            .collect();
        assert_eq!(lines, [1, 2]);
    }

    #[test]
    fn leaves_out_generated_files_that_change() {
        let directory = tempfile::tempdir().unwrap();
        let mut code = fixture(directory.path());
        let hidden = directory.path().join("Source/Intermediate/Hidden.h");
        code.update_file(&normalize(&hidden), Some(b"class UHidden {};"));
        code.prepare().unwrap();
        assert!(code.symbols_named("UHidden").is_empty());
        assert!(!is_source_file("Weapon.gen.cpp"));
        assert!(!is_source_file("Weapon.Generated.h"));
        assert!(is_source_file("Weapon.h"));
    }

    #[test]
    fn ignores_a_damaged_index() {
        let directory = tempfile::tempdir().unwrap();
        let code = fixture(directory.path());
        let (_, path) = code.indexes[0].saved_files().pop().unwrap();
        let folders = code.indexes[0].folders.clone();
        let saved = fs::read(&path).unwrap();
        drop(code);
        for length in [0, 7, 40, saved.len() / 2] {
            fs::write(&path, &saved[..length]).unwrap();
            let index = Index::open(
                folders.clone(),
                directory.path().join("index"),
                "test".into(),
            );
            assert!(index.symbols_named("UWeapon").is_empty());
        }
    }

    #[test]
    fn ranks_whole_names_first() {
        let score = |name: &str| match_score(name, b"actor");
        assert!(score("AActor") > score("AActorSpawner"));
        assert!(score("AActorSpawner") > score("FindActorByName"));
        assert_eq!(score("AbstractFile"), None);
        assert!(match_score("UAbilitySystemComponent", b"asc").is_some());
    }
}
