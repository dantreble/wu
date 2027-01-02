#![allow(clippy::disallowed_methods, reason = "tooling is exempt")]
//! `wu-unreal clangd`: sits between wu and clangd. clangd compiles only the
//! files that are open, for diagnostics, completion and exact answers there.
//! Questions about the rest of the code are answered from wu's own index, so
//! nothing waits for clangd to compile the engine.

mod deduced_type;
mod rename;
mod temporary_files;
mod tweaks;

use crate::code_index::resolver::{Document, Resolver, Target};
use crate::code_index::{CodeIndex, Found, file_key, is_source_file, is_under, normalize};
use crate::index_command;
use crate::index_scope::TargetExport;
use crate::lsp::{offset_at, read_body, write_body};
use crate::missing_includes::{self, ADD_MODULE_COMMAND, SHORTEST_COMPLETION};
use crate::missing_modules;
use crate::modules::Modules;
use crate::naming::{self, BooleanName};
use crate::setup::{DATABASE_DIR, DATABASE_FILE, HEADERS_READY, MODULES_FILE, SCOPE_FILE};
use crate::shared_pch;
use anyhow::{Context as _, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead as _, BufReader, BufWriter, Read as _};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, mpsc};
use std::time::{Duration, Instant, SystemTime};
use temporary_files::TemporaryFiles;
use tweaks::Tweak;
use url::Url;

/// How long clangd may take to improve on an answer the index already has. It
/// can need a minute to compile a file that was just opened.
const CLANGD_PATIENCE: Duration = Duration::from_millis(400);
/// How long to wait for the index when clangd's answer looks like a guess. The
/// first index of an engine takes minutes, and a jump that late is unwelcome.
const DEFINITION_PATIENCE: Duration = Duration::from_secs(5);
/// Words whose definition has another name.
const NAMED_ELSEWHERE: &[&str] = &["auto", "decltype", "final", "operator", "override", "this"];
/// How long wu may take to apply an edit.
const CLIENT_PATIENCE: Duration = Duration::from_secs(10);
/// clangd looks at its compile database again only this long after the last time.
const CLANGD_DATABASE_CACHE: Duration = Duration::from_millis(5500);
const INDEX_POLL: Duration = Duration::from_millis(10);
/// From the protocol: a valid request that could not be done.
const REQUEST_FAILED: i32 = -32803;
/// Brings Unreal's generated headers and the compile database up to date. Also
/// named in `crates/unreal_ui`.
const REFRESH_COMMAND: &str = "wu-unreal.refresh";
const SYMBOL_LIMIT: usize = 200;
const WATCH_REGISTRATION: &str = "wu-unreal/watch";
const PROGRESS_REQUEST: &str = "wu-unreal/progress";

#[derive(clap::Args)]
pub struct ClangdArgs {
    /// The clangd to run. Defaults to the one on PATH, then the one wu downloaded.
    #[arg(long)]
    clangd: Option<PathBuf>,
    /// Engine root. Overrides EngineAssociation.
    #[arg(long)]
    engine: Option<PathBuf>,
    /// Index these folders instead of the project here and its engine.
    #[arg(long, value_name = "FOLDER")]
    folder: Vec<PathBuf>,
    #[arg(last = true)]
    arguments: Vec<String>,
}

pub fn find_clangd() -> Option<PathBuf> {
    if let Some(bundled) = shared_pch::bundled_clangd() {
        return Some(bundled);
    }
    if let Ok(path) = which::which("clangd") {
        return Some(path);
    }
    let data = dirs::data_local_dir()?;
    let name = format!("clangd{}", std::env::consts::EXE_SUFFIX);
    ["Wu", "wu"]
        .iter()
        .filter_map(|folder| std::fs::read_dir(data.join(folder).join("languages/clangd")).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path().join("bin").join(&name))
        .filter(|path| path.is_file())
        .max_by_key(|path| {
            path.metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
        })
}

/// The parts of a message that decide where it goes.
#[derive(Deserialize)]
struct Envelope {
    id: Option<Value>,
    method: Option<String>,
}

struct Proxy {
    /// `None` until a saved or new index can answer.
    index: RwLock<Option<CodeIndex>>,
    /// Set once the index has something to answer with, or failed to load.
    is_index_ready: AtomicBool,
    /// Set once part of the index, usually the project's, can be searched while
    /// the engine is still being read.
    is_index_searchable: AtomicBool,
    /// Set once the index has every change made since it was saved.
    is_index_current: AtomicBool,
    next_request: AtomicU64,
    documents: Mutex<HashMap<String, Arc<String>>>,
    /// Booleans with the wrong name in the open files that are checked for it, for
    /// each version that clangd has not reported on yet.
    booleans: Mutex<HashMap<String, VecDeque<(Option<i64>, Arc<Vec<BooleanName>>)>>>,
    /// The refactoring that clangd was last asked for.
    tweak: Mutex<Option<Tweak>>,
    /// Files whose contents the index has not seen.
    changed: Mutex<HashSet<String>>,
    client: Mutex<BufWriter<std::io::Stdout>>,
    clangd: Mutex<ChildStdin>,
    /// Requests whose answer from clangd goes to a thread here first.
    waiting: Mutex<HashMap<String, mpsc::Sender<Value>>>,
    modules: Mutex<Modules>,
    /// Answers from wu to requests made here.
    client_answers: Mutex<HashMap<String, mpsc::Sender<Value>>>,
    initialize_id: Mutex<Option<Value>>,
    /// The project's module graph, and when its file was written.
    graph: Mutex<Option<(SystemTime, Arc<TargetExport>)>>,
    project_dir: PathBuf,
    engine: Option<PathBuf>,
    refresh: Mutex<Refresh>,
    outdated_headers: Mutex<OutdatedHeaders>,
}

/// Headers that UnrealHeaderTool has yet to generate, as for a class that was
/// just added or has moved to another line.
#[derive(Default)]
struct OutdatedHeaders {
    /// Files that include one, and when they were last written at the time.
    requested: HashMap<String, SystemTime>,
    /// Such files that have unsaved changes, and so may have no class on disk.
    unsaved: HashSet<String>,
    /// When the current refresh began, or the last one if it succeeded.
    refreshed: Option<SystemTime>,
}

impl OutdatedHeaders {
    /// Whether to refresh for `file`, which was last written at `written`. Once
    /// for each version of it: a header that is still missing then has a mistake
    /// in it, or belongs to a module that is not built here.
    fn should_refresh(&mut self, file: &str, written: SystemTime) -> bool {
        let previous = self.requested.insert(file.to_string(), written);
        previous != Some(written) && !self.covers(written)
    }

    fn covers(&self, written: SystemTime) -> bool {
        self.refreshed.is_some_and(|refreshed| written <= refreshed)
    }
}

/// Whether the compile database is being generated.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Refresh {
    #[default]
    Idle,
    Running,
    /// The project changed again meanwhile.
    Outdated,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn run(args: ClangdArgs) -> Result<()> {
    let program = args
        .clangd
        .or_else(find_clangd)
        .context("clangd is not installed: open a C++ file with wu's own indexer off once, and wu downloads it")?;
    let mut command = Command::new(&program);
    command
        .args(&args.arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let temporary_files = TemporaryFiles::create();
    match &temporary_files {
        Ok(temporary_files) => {
            for variable in ["TMPDIR", "TMP", "TEMP"] {
                command.env(variable, &temporary_files.folder);
            }
        }
        Err(error) => eprintln!("wu-unreal: clangd uses the shared temporary folder: {error:#}"),
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {}", program.display()))?;
    let clangd_input = child.stdin.take().context("no pipe to clangd")?;
    let clangd_output = child.stdout.take().context("no pipe from clangd")?;
    let proxy = Arc::new(Proxy {
        index: RwLock::new(None),
        is_index_ready: AtomicBool::new(false),
        is_index_searchable: AtomicBool::new(false),
        is_index_current: AtomicBool::new(false),
        next_request: AtomicU64::new(0),
        documents: Mutex::default(),
        booleans: Mutex::default(),
        tweak: Mutex::default(),
        changed: Mutex::default(),
        client: Mutex::new(BufWriter::new(std::io::stdout())),
        clangd: Mutex::new(clangd_input),
        waiting: Mutex::default(),
        modules: Mutex::default(),
        client_answers: Mutex::default(),
        initialize_id: Mutex::default(),
        graph: Mutex::default(),
        project_dir: std::env::current_dir()?,
        engine: args.engine.clone(),
        refresh: Mutex::default(),
        outdated_headers: Mutex::default(),
    });

    std::thread::spawn({
        let proxy = proxy.clone();
        move || {
            let mut reader = BufReader::new(std::io::stdin());
            loop {
                match read_body(&mut reader) {
                    Ok(Some(body)) => {
                        if let Err(error) =
                            proxy.from_client(body, args.engine.as_deref(), &args.folder)
                        {
                            eprintln!("wu-unreal: {error:#}");
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        eprintln!("wu-unreal: reading from wu: {error:#}");
                        break;
                    }
                }
            }
            // wu is gone or asked to exit, and clangd exits at the end of its input.
            std::process::exit(0);
        }
    });

    let mut reader = BufReader::new(clangd_output);
    while let Some(body) = read_body(&mut reader)? {
        proxy.from_clangd(body)?;
    }
    let status = child.wait()?;
    std::process::exit(status.code().unwrap_or(1));
}

impl Proxy {
    fn send_to_client(&self, message: &Value) -> Result<()> {
        write_body(&mut *lock(&self.client), &serde_json::to_vec(message)?)
    }

    fn send_to_clangd(&self, body: &[u8]) -> Result<()> {
        write_body(&mut *lock(&self.clangd), body)
    }

    fn from_clangd(self: &Arc<Self>, body: Vec<u8>) -> Result<()> {
        if mentions_outdated_header(&body)
            && let Some(path) = file_with_outdated_header(&serde_json::from_slice(&body)?)
        {
            self.generate_headers_for(path);
        }
        if lock(&self.initialize_id).is_some() {
            let mut message: Value = serde_json::from_slice(&body)?;
            if message.get("method").is_none()
                && message.get("id") == lock(&self.initialize_id).as_ref()
            {
                *lock(&self.initialize_id) = None;
                advertise_command(&mut message);
                return self.send_to_client(&message);
            }
        }
        if !lock(&self.waiting).is_empty() {
            let envelope: Envelope = serde_json::from_slice(&body)?;
            if envelope.method.is_none()
                && let Some(id) = envelope.id
                && let Some(sender) = lock(&self.waiting).remove(&id.to_string())
            {
                // Nobody listens once the index has answered instead.
                sender.send(serde_json::from_slice(&body)?).ok();
                return Ok(());
            }
        }
        if !lock(&self.booleans).is_empty() || lock(&self.tweak).is_some() {
            let envelope: Envelope = serde_json::from_slice(&body)?;
            match envelope.method.as_deref() {
                Some("textDocument/publishDiagnostics") => {
                    let mut message: Value = serde_json::from_slice(&body)?;
                    self.add_naming_diagnostics(&mut message);
                    return self.send_to_client(&message);
                }
                Some("workspace/applyEdit") => {
                    if let Some(tweak) = lock(&self.tweak).take() {
                        let mut message: Value = serde_json::from_slice(&body)?;
                        let proxy = self.clone();
                        // Naming asks clangd, whose answer this thread has to read.
                        std::thread::spawn(move || {
                            if let Some(edit) = message.pointer_mut("/params/edit") {
                                proxy.correct_tweak(&tweak, edit);
                            }
                            if let Err(error) = proxy.send_to_client(&message) {
                                eprintln!("wu-unreal: refactoring: {error:#}");
                            }
                        });
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        write_body(&mut *lock(&self.client), &body)
    }

    fn from_client(
        self: &Arc<Self>,
        body: Vec<u8>,
        engine: Option<&Path>,
        folders: &[PathBuf],
    ) -> Result<()> {
        let envelope: Envelope = serde_json::from_slice(&body)?;
        let Some(method) = envelope.method else {
            let is_ours = matches!(
                envelope.id.as_ref().and_then(Value::as_str),
                Some(WATCH_REGISTRATION | PROGRESS_REQUEST)
            );
            let answered = envelope
                .id
                .as_ref()
                .and_then(|id| lock(&self.client_answers).remove(&id.to_string()));
            return if let Some(sender) = answered {
                sender.send(serde_json::from_slice(&body)?).ok();
                Ok(())
            } else if is_ours {
                Ok(())
            } else {
                self.send_to_clangd(&body)
            };
        };
        match method.as_str() {
            "initialize" => {
                *lock(&self.initialize_id) = envelope.id;
                self.send_to_clangd(&body)
            }
            "workspace/executeCommand" => {
                let message: Value = serde_json::from_slice(&body)?;
                let command = message
                    .pointer("/params/command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if ![ADD_MODULE_COMMAND, REFRESH_COMMAND, naming::RENAME_COMMAND]
                    .contains(&command.as_str())
                {
                    *lock(&self.tweak) = Tweak::requested(&message);
                    return self.send_to_clangd(&body);
                }
                let id = envelope.id.context("a request without an id")?;
                if command == REFRESH_COMMAND {
                    // With files, only if no refresh has seen them yet.
                    let files = message.pointer("/params/arguments");
                    let is_covered = files.and_then(Value::as_array).is_some_and(|files| {
                        !files.is_empty()
                            && files.iter().filter_map(Value::as_str).all(|file| {
                                let written = Path::new(file).metadata();
                                written.and_then(|metadata| metadata.modified()).is_ok_and(
                                    |written| lock(&self.outdated_headers).covers(written),
                                )
                            })
                    });
                    let answer = if is_covered || self.start_refresh() {
                        json!({ "result": null })
                    } else {
                        json!({ "error": {
                            "code": REQUEST_FAILED,
                            "message": "Set up the project with `wu-unreal setup` first",
                        } })
                    };
                    return self.respond(&id, answer);
                }
                let proxy = self.clone();
                std::thread::spawn(move || {
                    let argument = message
                        .pointer("/params/arguments/0")
                        .unwrap_or(&Value::Null);
                    if command == ADD_MODULE_COMMAND {
                        if let Err(error) = proxy.add_module(argument) {
                            proxy.show_error(&format!("Could not add the module: {error:#}"));
                        }
                    } else if let Err(error) = proxy.apply_rename(argument) {
                        proxy.show_error(&format!("{error:#}"));
                    }
                    if let Err(error) = proxy.respond(&id, json!({ "result": null })) {
                        eprintln!("wu-unreal: answering {command}: {error:#}");
                    }
                });
                Ok(())
            }
            "initialized" => {
                self.send_to_clangd(&body)?;
                self.watch_files()?;
                let proxy = self.clone();
                let engine = engine.map(Path::to_path_buf);
                let folders = folders.to_vec();
                std::thread::spawn(move || {
                    if let Err(error) = proxy.load_index(engine.as_deref(), &folders) {
                        eprintln!("wu-unreal: indexing: {error:#}");
                    }
                    proxy.is_index_ready.store(true, Ordering::Release);
                });
                Ok(())
            }
            "textDocument/didOpen" | "textDocument/didChange" | "textDocument/didClose" => {
                self.track_document(&method, &serde_json::from_slice(&body)?);
                self.send_to_clangd(&body)
            }
            "textDocument/didSave" => {
                self.send_to_clangd(&body)?;
                let message: Value = serde_json::from_slice(&body)?;
                let path = message
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .and_then(path_of);
                if let Some(path) = path
                    && lock(&self.outdated_headers).unsaved.remove(&path)
                {
                    self.generate_headers_for(path);
                }
                Ok(())
            }
            "workspace/didChangeWatchedFiles" => {
                let message: Value = serde_json::from_slice(&body)?;
                let changes = message.pointer("/params/changes").and_then(Value::as_array);
                let open = lock(&self.documents);
                for path in changes
                    .into_iter()
                    .flatten()
                    .filter_map(|change| path_of(change.get("uri")?.as_str()?))
                    .filter(|path| is_source_file(path) && !open.contains_key(path))
                {
                    lock(&self.changed).insert(path);
                }
                drop(open);
                self.send_to_clangd(&body)
            }
            "textDocument/definition"
            | "textDocument/references"
            | "textDocument/implementation"
            | "textDocument/rename"
            | "textDocument/completion"
            | "textDocument/codeAction"
            | "workspace/symbol" => {
                let message: Value = serde_json::from_slice(&body)?;
                let id = envelope.id.context("a request without an id")?;
                let (sender, receiver) = mpsc::channel();
                lock(&self.waiting).insert(id.to_string(), sender);
                self.send_to_clangd(&body)?;
                let proxy = self.clone();
                std::thread::spawn(move || {
                    let params = message.get("params").unwrap_or(&Value::Null);
                    let answer = match method.as_str() {
                        "textDocument/completion" => proxy.complete(params, &receiver),
                        "textDocument/codeAction" => proxy.code_actions(params, &receiver),
                        _ => proxy.answer(&method, params, &id, &receiver),
                    };
                    let answer = answer.unwrap_or_else(|| json!({ "result": null }));
                    if let Err(error) = proxy.respond(&id, answer) {
                        eprintln!("wu-unreal: answering {method}: {error:#}");
                    }
                });
                Ok(())
            }
            _ => self.send_to_clangd(&body),
        }
    }

    fn respond(&self, id: &Value, mut answer: Value) -> Result<()> {
        answer["jsonrpc"] = json!("2.0");
        answer["id"] = id.clone();
        self.send_to_client(&answer)
    }

    /// Asks wu to report files changed by other programs, such as git.
    fn watch_files(&self) -> Result<()> {
        self.send_to_client(&json!({
            "jsonrpc": "2.0",
            "id": WATCH_REGISTRATION,
            "method": "client/registerCapability",
            "params": { "registrations": [{
                "id": WATCH_REGISTRATION,
                "method": "workspace/didChangeWatchedFiles",
                "registerOptions": { "watchers": [
                    { "globPattern": "**/*.{h,hh,hpp,hxx,inl,ipp,c,cc,cpp,cxx}" },
                ] },
            }] },
        }))
    }

    fn load_index(&self, engine: Option<&Path>, folders: &[PathBuf]) -> Result<()> {
        let index = index_command::open_for(Path::new("."), engine, folders)?;
        let refreshes: Vec<_> = index
            .indexes
            .iter()
            .map(|index| index.start_refresh())
            .collect();
        let write = || self.index.write().unwrap_or_else(PoisonError::into_inner);
        // The saved version can answer while changes are looked for.
        let has_saved = index
            .indexes
            .iter()
            .all(|index| index.statistics().files > 0);
        *write() = Some(index);
        self.is_index_ready.store(has_saved, Ordering::Release);

        self.send_to_client(&json!({
            "jsonrpc": "2.0",
            "id": PROGRESS_REQUEST,
            "method": "window/workDoneProgress/create",
            "params": { "token": PROGRESS_REQUEST },
        }))?;
        let report = |value: Value| {
            self.send_to_client(&json!({
                "jsonrpc": "2.0",
                "method": "$/progress",
                "params": { "token": PROGRESS_REQUEST, "value": value },
            }))
        };
        report(json!({ "kind": "begin", "title": "Indexing Unreal code", "percentage": 0 }))?;
        let last_report = Mutex::new(Instant::now());
        let mut result = Ok(());
        for (position, refresh) in refreshes.into_iter().enumerate() {
            let refreshed = refresh.run(false, &|done, total| {
                let mut last_report = lock(&last_report);
                if last_report.elapsed() >= Duration::from_millis(250) {
                    *last_report = Instant::now();
                    report(json!({
                        "kind": "report",
                        "message": format!("{done}/{total}"),
                        "percentage": done * 100 / total.max(1),
                    }))
                    .ok();
                }
            });
            let finished = refreshed.and_then(|refreshed| {
                match write()
                    .as_mut()
                    .and_then(|index| index.indexes.get_mut(position))
                {
                    Some(index) => {
                        let finished = index.finish_refresh(refreshed);
                        if index.statistics().files > 0 {
                            self.is_index_searchable.store(true, Ordering::Release);
                        }
                        finished
                    }
                    None => Ok(()),
                }
            });
            if finished.is_err() {
                result = finished;
            }
        }
        // Unsaved text takes the place of what was read from disk.
        let open: Vec<String> = lock(&self.documents).keys().cloned().collect();
        lock(&self.changed).extend(open);
        self.is_index_current
            .store(result.is_ok(), Ordering::Release);
        report(json!({ "kind": "end" }))?;
        result
    }

    fn track_document(&self, method: &str, message: &Value) {
        let Some(path) = message
            .pointer("/params/textDocument/uri")
            .and_then(Value::as_str)
            .and_then(path_of)
        else {
            return;
        };
        let version = message
            .pointer("/params/textDocument/version")
            .and_then(Value::as_i64);
        let is_checked = method == "textDocument/didOpen"
            && naming::is_checked(&self.project_dir, &path)
            || lock(&self.booleans).contains_key(&path);
        let mut documents = lock(&self.documents);
        match method {
            "textDocument/didOpen" => {
                let text = message
                    .pointer("/params/textDocument/text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                documents.insert(path.clone(), Arc::new(text.to_string()));
            }
            "textDocument/didChange" => {
                if let Some(text) = documents.get_mut(&path) {
                    let text = Arc::make_mut(text);
                    for change in message
                        .pointer("/params/contentChanges")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        apply_change(text, change);
                    }
                }
            }
            _ => {
                documents.remove(&path);
                lock(&self.booleans).remove(&path);
            }
        }
        let text = documents.get(&path).filter(|_| is_checked).cloned();
        drop(documents);
        if let Some(text) = text {
            let found = Arc::new(naming::misnamed_booleans(&text));
            lock(&self.booleans)
                .entry(path.clone())
                .or_default()
                .push_back((version, found));
        }
        lock(&self.changed).insert(path);
    }

    fn add_naming_diagnostics(&self, message: &mut Value) {
        let Some(path) = message
            .pointer("/params/uri")
            .and_then(Value::as_str)
            .and_then(path_of)
        else {
            return;
        };
        let version = message.pointer("/params/version").and_then(Value::as_i64);
        let found = {
            let mut booleans = lock(&self.booleans);
            let Some(versions) = booleans.get_mut(&path) else {
                return;
            };
            // The same version can be reported on again, but not an earlier one.
            while versions.len() > 1
                && version.is_none_or(|version| versions[0].0.is_some_and(|known| known < version))
            {
                versions.pop_front();
            }
            versions
                .front()
                .filter(|(known, _)| version.is_none() || *known == version)
                .map(|(_, found)| found.clone())
        };
        if let Some(found) = found
            && let Some(diagnostics) = message
                .pointer_mut("/params/diagnostics")
                .and_then(Value::as_array_mut)
        {
            naming::add_diagnostics(diagnostics, &found);
        }
    }

    /// Gives the index the current text of edited files, then runs `query`.
    /// `None` while there is no index.
    fn with_index<T>(&self, query: impl FnOnce(&CodeIndex) -> T) -> Option<T> {
        let changed: Vec<String> = lock(&self.changed).drain().collect();
        let mut guard = self.index.write().unwrap_or_else(PoisonError::into_inner);
        let Some(index) = guard.as_mut() else {
            lock(&self.changed).extend(changed);
            return None;
        };
        for path in changed.iter().filter(|path| is_source_file(path)) {
            let open = lock(&self.documents).get(path).cloned();
            match open {
                Some(text) => index.update_file(path, Some(text.as_bytes())),
                None => {
                    let contents = crate::code_index::read_source(Path::new(path)).ok();
                    index.update_file(path, contents.as_deref());
                }
            }
        }
        if let Err(error) = index.prepare() {
            eprintln!("wu-unreal: indexing edited files: {error:#}");
        }
        drop(guard);
        let guard = self.index.read().unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().map(query)
    }

    /// Waits until the index can answer, which clangd can take many seconds to
    /// do for a file that was just opened. Returns clangd's answer if it came
    /// first.
    fn wait_for_index(
        &self,
        clangd: &mpsc::Receiver<Value>,
        method: &str,
        name: Option<&str>,
    ) -> Option<Value> {
        let mut answer = None;
        let mut deadline = None;
        while !(self.is_index_ready.load(Ordering::Acquire)
            || method == "workspace/symbol" && self.is_index_searchable.load(Ordering::Acquire))
        {
            if answer.is_some() {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Some(json!({ "result": null }));
                }
                std::thread::sleep(INDEX_POLL);
                continue;
            }
            answer = match clangd.recv_timeout(INDEX_POLL) {
                Ok(answer) => Some(answer),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            // Other answers from clangd only cover the open files.
            if method == "textDocument/definition"
                && let Some(answer) = &answer
            {
                let locations = answer.get("result").and_then(Value::as_array);
                let is_trusted = locations.into_iter().flatten().any(|location| {
                    name.is_none_or(|name| {
                        NAMED_ELSEWHERE.contains(&name) || self.confirms(location, name, &[])
                    })
                });
                if is_trusted {
                    break;
                }
                deadline = Some(Instant::now() + DEFINITION_PATIENCE);
            }
        }
        answer
    }

    fn answer(
        &self,
        method: &str,
        params: &Value,
        id: &Value,
        clangd: &mpsc::Receiver<Value>,
    ) -> Option<Value> {
        let place = self.position(params).and_then(|(path, text, offset)| {
            let document = Document::new(path.into(), text.as_bytes().to_vec());
            let token = document.token_at(offset)?;
            Some((document, token))
        });
        if method == "textDocument/rename" {
            return self.rename(params, place, clangd);
        }
        let name = place
            .as_ref()
            .map(|(document, token)| document.name(*token));
        let early = self.wait_for_index(clangd, method, name);
        let (sender, answered) = mpsc::channel();
        let clangd = match early {
            Some(answer) => {
                if method == "textDocument/definition"
                    && !self.is_index_ready.load(Ordering::Acquire)
                {
                    return Some(answer);
                }
                sender.send(answer).ok();
                &answered
            }
            None => clangd,
        };

        if method == "workspace/symbol" {
            let query = params.get("query").and_then(Value::as_str).unwrap_or("");
            let found = self
                .with_index(|index| index.search(query, SYMBOL_LIMIT))
                .filter(|found| !found.is_empty());
            let Some(found) = found else {
                return clangd.recv().ok();
            };
            self.stop_waiting(id);
            return Some(
                json!({ "result": found.iter().map(symbol_information).collect::<Vec<_>>() }),
            );
        }

        let Some((document, token)) = place else {
            return clangd.recv().ok();
        };
        match method {
            "textDocument/definition" => {
                let own = self
                    .with_index(|index| {
                        match Resolver::new(index).definitions(&document, token)? {
                            Target::Symbols(found) => {
                                Some(found.iter().map(location).collect::<Vec<_>>())
                            }
                            // clangd is exact here, and quick once the file is compiled.
                            Target::Local(declaration) => {
                                let declared = document.location(declaration)?;
                                Some(vec![range_location(
                                    &document.path,
                                    declared.line,
                                    declared.column,
                                    declared.length,
                                )])
                            }
                        }
                    })
                    .flatten()
                    .unwrap_or_default();
                let exact = if own.is_empty() {
                    clangd.recv().ok()
                } else {
                    clangd.recv_timeout(CLANGD_PATIENCE).ok()
                };
                let Some(mut exact) = exact else {
                    self.stop_waiting(id);
                    return Some(json!({ "result": own }));
                };
                match exact.get_mut("result").and_then(Value::as_array_mut) {
                    Some(locations) if !locations.is_empty() => {
                        let name = document.name(token).to_string();
                        if !own.is_empty()
                            && !locations
                                .iter()
                                .any(|location| self.confirms(location, &name, &own))
                        {
                            return Some(json!({ "result": own }));
                        }
                        self.with_index(|index| {
                            let resolver = Resolver::new(index);
                            for location in locations {
                                replace_with_body(&resolver, location, &name, &document, token);
                            }
                        });
                        Some(exact)
                    }
                    _ if own.is_empty() => Some(exact),
                    _ => Some(json!({ "result": own })),
                }
            }
            "textDocument/implementation" => {
                let own = self
                    .with_index(|index| {
                        let resolver = Resolver::new(index);
                        match resolver.resolve(&document, token)? {
                            Target::Symbols(found) => Some(
                                resolver
                                    .implementations(&found)
                                    .iter()
                                    .map(location)
                                    .collect::<Vec<_>>(),
                            ),
                            Target::Local(_) => None,
                        }
                    })
                    .flatten()
                    .unwrap_or_default();
                if own.is_empty() {
                    return clangd.recv().ok();
                }
                self.stop_waiting(id);
                Some(json!({ "result": own }))
            }
            _ => {
                let own = self
                    .with_index(|index| index.references(&document, token))
                    .unwrap_or_default();
                let own: Vec<Value> = own
                    .iter()
                    .filter(|reference| reference.is_certain)
                    .map(|reference| {
                        range_location(
                            &reference.path,
                            reference.line,
                            reference.column,
                            reference.length,
                        )
                    })
                    .collect();
                if own.is_empty() {
                    return clangd.recv().ok();
                }
                self.stop_waiting(id);
                Some(json!({ "result": own }))
            }
        }
    }

    fn rename(
        &self,
        params: &Value,
        place: Option<(Document, usize)>,
        clangd: &mpsc::Receiver<Value>,
    ) -> Option<Value> {
        // clangd's answer is needed even so: it checks the new name.
        let mut answer = clangd.recv().ok()?;
        let has_edit = answer.get("result").is_some_and(Value::is_object);
        let Some((document, token)) = place.filter(|_| has_edit) else {
            return Some(answer);
        };
        let name = document.name(token);
        let is_private =
            !rename::is_header(&document.path) && self.is_declared_here(params, &document.path);
        let refuse = |reason: String| {
            let message = format!("Nothing was renamed: {reason}");
            Some(json!({ "error": { "code": REQUEST_FAILED, "message": message } }))
        };
        let deadline = Instant::now() + DEFINITION_PATIENCE;
        while !self.is_index_current.load(Ordering::Acquire) {
            if is_private {
                return Some(answer);
            }
            if Instant::now() >= deadline {
                return refuse(format!(
                    "the code index is not ready, so uses of {name} in other files could be missed"
                ));
            }
            std::thread::sleep(INDEX_POLL);
        }
        match self.with_index(|index| rename::uses(index, &document, token, is_private)) {
            Some(rename::Uses::OnlyHere) => Some(answer),
            Some(rename::Uses::Everywhere { certain, unsure }) => {
                let new_name = params.get("newName")?.as_str()?;
                rename::add_uses(answer.get_mut("result")?, &certain, name, new_name);
                if unsure > 0 {
                    self.warn(&format!(
                        "{unsure} other uses of the name {name} were not renamed, because it is unclear what they refer to"
                    ));
                }
                Some(answer)
            }
            Some(rename::Uses::Engine) => refuse(format!("{name} is declared in the engine")),
            Some(rename::Uses::Unknown) | None => refuse(format!(
                "other files use the name {name}, and it is unclear whether they mean this one"
            )),
        }
    }

    fn warn(&self, message: &str) {
        let sent = self.send_to_client(&json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": { "type": 2, "message": message },
        }));
        if let Err(error) = sent {
            eprintln!("wu-unreal: showing a warning: {error:#}");
        }
    }

    /// Whether clangd finds the declaration in the same file, which for a `.cpp`
    /// file means that no other file can use it.
    fn is_declared_here(&self, params: &Value, path: &str) -> bool {
        let answer = self.ask_clangd(
            "textDocument/declaration",
            json!({
                "textDocument": params.get("textDocument"),
                "position": params.get("position"),
            }),
        );
        let locations = answer
            .as_ref()
            .and_then(|answer| answer.get("result")?.as_array());
        locations.is_some_and(|locations| {
            !locations.is_empty()
                && locations.iter().all(|location| {
                    location
                        .get("uri")
                        .and_then(Value::as_str)
                        .and_then(path_of)
                        .is_some_and(|declared| file_key(&declared) == file_key(path))
                })
        })
    }

    fn ask_clangd(&self, method: &str, params: Value) -> Option<Value> {
        let number = self.next_request.fetch_add(1, Ordering::Relaxed);
        let id = json!(format!("wu-unreal/request/{number}"));
        let (sender, receiver) = mpsc::channel();
        lock(&self.waiting).insert(id.to_string(), sender);
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(error) = self.send_to_clangd(request.to_string().as_bytes()) {
            eprintln!("wu-unreal: asking clangd for {method}: {error:#}");
            return None;
        }
        receiver.recv().ok()
    }

    /// clangd's completions, and types from headers this file does not include.
    fn complete(&self, params: &Value, clangd: &mpsc::Receiver<Value>) -> Option<Value> {
        let typed = self.is_index_ready.load(Ordering::Acquire).then(|| {
            let (path, text, offset) = self.position(params)?;
            let document = Document::new(path.into(), text.as_bytes().to_vec());
            let typed = missing_includes::typed_name(&document, offset)?;
            Some((document, typed))
        });
        let Some((document, typed)) = typed.flatten() else {
            return clangd.recv().ok();
        };
        // clangd is still working on its answer meanwhile. The index is used as
        // it is: this runs on every key press, too often to update it.
        let (items, is_cut_short) = if typed.prefix.len() < SHORTEST_COMPLETION {
            // Asks again for the next letter.
            (Vec::new(), true)
        } else {
            let index = self.index.read().unwrap_or_else(PoisonError::into_inner);
            index.as_ref().map_or_else(Default::default, |index| {
                missing_includes::completions(index, &mut lock(&self.modules), &document, &typed)
            })
        };
        let mut answer = clangd.recv().ok()?;
        if answer.get("error").is_none() {
            let index = self.index.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(index) = index.as_ref() {
                missing_includes::include_definitions(
                    index,
                    &mut lock(&self.modules),
                    &document,
                    &mut answer,
                );
            }
            drop(index);
            missing_includes::add_completions(&mut answer, &typed.prefix, items, is_cut_short);
        }
        Some(answer)
    }

    /// clangd's code actions, and includes for the names it does not know.
    fn code_actions(&self, params: &Value, clangd: &mpsc::Receiver<Value>) -> Option<Value> {
        let mut answer = clangd.recv().ok()?;
        self.add_naming_fixes(params, &mut answer);
        if let Some(fixes) = self.include_fixes(params) {
            missing_includes::add_quick_fixes(&mut answer, fixes);
        }
        Some(answer)
    }

    fn add_naming_fixes(&self, params: &Value, answer: &mut Value) {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return;
        };
        let reported = params
            .pointer("/context/diagnostics")
            .and_then(Value::as_array);
        let Some(path) = path_of(uri).filter(|_| reported.is_some_and(|all| !all.is_empty()))
        else {
            return;
        };
        let Some(text) = lock(&self.documents).get(&path).cloned() else {
            return;
        };
        let document = Document::new(path.as_str().into(), text.as_bytes().to_vec());
        if let Some(actions) = answer.get_mut("result").and_then(Value::as_array_mut) {
            for action in actions {
                if action.pointer("/command/command") != Some(&json!(naming::RENAME_COMMAND)) {
                    continue;
                }
                let Some((_, _, offset)) = action
                    .pointer("/command/arguments/0")
                    .and_then(|argument| self.position(argument))
                else {
                    continue;
                };
                if let Some(token) = document.token_at(offset) {
                    naming::correct_fix(&document, token, action);
                }
            }
        }
        let wants_fixes = params
            .pointer("/context/only")
            .and_then(Value::as_array)
            .is_none_or(|kinds| kinds.iter().any(|kind| kind == "quickfix"));
        if !wants_fixes || !lock(&self.booleans).contains_key(&path) {
            return;
        }
        let fixes = naming::misnamed_booleans(&text)
            .into_iter()
            .filter(|boolean| {
                let diagnostic = boolean.diagnostic();
                reported.into_iter().flatten().any(|reported| {
                    reported.get("range") == diagnostic.get("range")
                        && reported.get("message") == diagnostic.get("message")
                })
            })
            .map(|boolean| boolean.fix(uri))
            .collect();
        missing_includes::add_quick_fixes(answer, fixes);
    }

    /// Renames like `textDocument/rename`, for the fix of a name. clangd would
    /// only change the open files.
    fn apply_rename(&self, params: &Value) -> Result<()> {
        let place = self.position(params).and_then(|(path, text, offset)| {
            let document = Document::new(path.into(), text.as_bytes().to_vec());
            let token = document.token_at(offset)?;
            Some((document, token))
        });
        let (sender, receiver) = mpsc::channel();
        if let Some(answer) = self.ask_clangd("textDocument/rename", params.clone()) {
            sender.send(answer).ok();
        }
        let answer = self
            .rename(params, place, &receiver)
            .context("clangd did not answer the rename")?;
        if let Some(message) = answer.pointer("/error/message").and_then(Value::as_str) {
            anyhow::bail!("{message}");
        }
        let edit = answer
            .get("result")
            .filter(|edit| edit.is_object())
            .context("there is nothing to rename")?;
        let applied = self.ask_client("workspace/applyEdit", json!({ "edit": edit }))?;
        anyhow::ensure!(
            applied.pointer("/result/applied") == Some(&json!(true)),
            "wu did not apply the rename"
        );
        Ok(())
    }

    fn include_fixes(&self, params: &Value) -> Option<Vec<Value>> {
        let wants_fixes = params
            .pointer("/context/only")
            .and_then(Value::as_array)
            .is_none_or(|kinds| kinds.iter().any(|kind| kind == "quickfix"));
        if !wants_fixes || !self.is_index_ready.load(Ordering::Acquire) {
            return None;
        }
        let diagnostics = params.pointer("/context/diagnostics")?.as_array()?;
        if diagnostics.is_empty() {
            return None;
        }
        let uri = params.pointer("/textDocument/uri")?.as_str()?;
        let path = path_of(uri)?;
        let text = lock(&self.documents).get(&path)?.clone();
        let document = Document::new(path.into(), text.as_bytes().to_vec());
        // Modules may have been added since the last time.
        let mut modules = Modules::default();
        let candidates = self.with_index(|index| {
            missing_includes::candidates(index, &mut modules, &document, diagnostics)
        })?;
        let graph = self.module_graph();
        let fixes =
            missing_includes::quick_fixes(&document, uri, &candidates, diagnostics, |candidate| {
                missing_modules::plan(
                    &mut modules,
                    graph.as_deref(),
                    &self.project_dir,
                    &document.path,
                    &candidate.header,
                )
                .map(|plan| plan.description)
            });
        *lock(&self.modules) = modules;
        Some(fixes)
    }

    /// UnrealBuildTool's module graph, from the last time the project was set up.
    fn module_graph(&self) -> Option<Arc<TargetExport>> {
        let path = self.project_dir.join(DATABASE_DIR).join(MODULES_FILE);
        let written = path.metadata().and_then(|metadata| metadata.modified());
        let mut graph = lock(&self.graph);
        let Ok(written) = written else {
            *graph = None;
            return None;
        };
        if graph.as_ref().is_none_or(|(known, _)| *known != written) {
            *graph = match TargetExport::load(&path) {
                Ok(export) => Some((written, Arc::new(export))),
                Err(error) => {
                    eprintln!("wu-unreal: {error:#}");
                    None
                }
            };
        }
        graph.as_ref().map(|(_, export)| export.clone())
    }

    /// Runs a quick fix that changes the project's files. They are written to
    /// disk rather than edited in wu, because the build reads them from there
    /// and wu does not say what an unsaved `Build.cs` holds.
    fn add_module(self: &Arc<Self>, argument: &Value) -> Result<()> {
        let uri = argument
            .get("uri")
            .and_then(Value::as_str)
            .context("no file")?;
        let header = argument
            .get("header")
            .and_then(Value::as_str)
            .context("no header")?;
        let path = path_of(uri).context("not a file")?;
        let text = lock(&self.documents)
            .get(&path)
            .cloned()
            .context("the file is closed")?;
        let document = Document::new(path.into(), text.as_bytes().to_vec());
        let mut modules = Modules::default();
        let candidate = missing_includes::header_candidate(&mut modules, &document, header)
            .context("the header cannot be included")?;
        let plan = missing_modules::plan(
            &mut modules,
            self.module_graph().as_deref(),
            &self.project_dir,
            &document.path,
            header,
        );
        if let Some(plan) = &plan {
            plan.apply()?;
        }
        if let Some(edit) = missing_includes::include_edit(&document, &candidate.include) {
            let answer = self.ask_client(
                "workspace/applyEdit",
                json!({ "edit": { "changes": { uri: [edit] } } }),
            )?;
            anyhow::ensure!(
                answer.pointer("/result/applied") == Some(&json!(true)),
                "wu did not apply the include"
            );
        }
        if plan.is_some() {
            self.start_refresh();
        }
        Ok(())
    }

    fn ask_client(&self, method: &str, params: Value) -> Result<Value> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = json!(format!(
            "wu-unreal/{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let (sender, receiver) = mpsc::channel();
        lock(&self.client_answers).insert(id.to_string(), sender);
        self.send_to_client(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let answer = receiver.recv_timeout(CLIENT_PATIENCE);
        lock(&self.client_answers).remove(&id.to_string());
        answer.with_context(|| format!("wu did not answer {method}"))
    }

    fn show_error(&self, message: &str) {
        eprintln!("wu-unreal: {message}");
        let shown = self.send_to_client(&json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": { "type": 1, "message": message },
        }));
        if let Err(error) = shown {
            eprintln!("wu-unreal: showing an error: {error:#}");
        }
    }

    /// Starts a refresh when a header that Unreal generates is missing or
    /// outdated, as for a class that was just added, from wu or elsewhere.
    fn generate_headers_for(self: &Arc<Self>, path: String) {
        if !is_under(&path, &normalize(&self.project_dir)) {
            return;
        }
        let Ok(contents) = std::fs::read(&path) else {
            return;
        };
        let text = lock(&self.documents).get(&path).cloned();
        if text.is_some_and(|text| !is_saved_as(&text, &contents)) {
            lock(&self.outdated_headers).unsaved.insert(path);
            return;
        }
        let written = Path::new(&path)
            .metadata()
            .and_then(|metadata| metadata.modified());
        let should_refresh = written
            .is_ok_and(|written| lock(&self.outdated_headers).should_refresh(&path, written));
        if should_refresh {
            self.start_refresh();
        }
    }

    /// Generates Unreal's headers and the compile database again, so that clangd
    /// finds those of an added class or module. Returns whether it could.
    fn start_refresh(self: &Arc<Self>) -> bool {
        // Nothing to refresh in a project that was never set up.
        if !self.project_dir.join(DATABASE_FILE).exists() {
            return false;
        }
        let previous = {
            let mut refresh = lock(&self.refresh);
            let next = match *refresh {
                Refresh::Idle => Refresh::Running,
                Refresh::Running | Refresh::Outdated => Refresh::Outdated,
            };
            std::mem::replace(&mut *refresh, next)
        };
        if previous != Refresh::Idle {
            return true;
        }
        let proxy = self.clone();
        std::thread::spawn(move || {
            let token = "wu-unreal/refresh";
            let report = |value: Value| {
                proxy
                    .send_to_client(&json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": { "token": token, "value": value },
                    }))
                    .ok();
            };
            proxy
                .ask_client("window/workDoneProgress/create", json!({ "token": token }))
                .ok();
            report(json!({ "kind": "begin", "title": "Refreshing the Unreal project" }));
            loop {
                let result = proxy.refresh_project();
                let is_done = {
                    let mut refresh = lock(&proxy.refresh);
                    let is_done = *refresh != Refresh::Outdated;
                    *refresh = if is_done {
                        Refresh::Idle
                    } else {
                        Refresh::Running
                    };
                    is_done
                };
                if is_done {
                    if let Err(error) = result {
                        proxy.show_error(&format!("Could not refresh the project: {error:#}"));
                    }
                    break;
                }
            }
            report(json!({ "kind": "end" }));
        });
        true
    }

    fn refresh_project(&self) -> Result<()> {
        lock(&self.outdated_headers).refreshed = Some(SystemTime::now());
        let result = self.run_setup();
        if result.is_err() {
            lock(&self.outdated_headers).refreshed = None;
        }
        result
    }

    fn run_setup(&self) -> Result<()> {
        let database = self.project_dir.join(DATABASE_FILE);
        let written = || database.metadata().and_then(|file| file.modified()).ok();
        let database_written = written();
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("setup")
            .arg(&self.project_dir)
            .args(["--quiet", "--refresh"]);
        if let Some(engine) = &self.engine {
            command.arg("--engine").arg(engine);
        }
        // The first line names the scope the project was set up with.
        let scope = std::fs::read_to_string(self.project_dir.join(DATABASE_DIR).join(SCOPE_FILE))
            .unwrap_or_default();
        if let Some(scope) = scope.lines().next().filter(|scope| !scope.is_empty()) {
            command.arg("--index").arg(scope);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let output = child.stdout.take().context("no output from setup")?;
        let mut error_output = child.stderr.take().context("no errors from setup")?;
        let errors = std::thread::spawn(move || {
            let mut errors = Vec::new();
            error_output.read_to_end(&mut errors).ok();
            errors
        });
        for line in BufReader::new(output).lines() {
            // clangd needs nothing else for a class in a module it knows: it
            // borrows the command of a file nearby.
            if line? == HEADERS_READY {
                self.compile_open_files()?;
            }
        }
        let status = child.wait()?;
        let errors = errors.join().unwrap_or_default();
        if !status.success() {
            let errors = String::from_utf8_lossy(&errors);
            let reason = errors.lines().rfind(|line| !line.trim().is_empty());
            anyhow::bail!(
                "{}",
                reason
                    .unwrap_or("wu-unreal setup failed")
                    .trim_start_matches("wu-unreal: ")
            );
        }
        if written() != database_written {
            std::thread::sleep(CLANGD_DATABASE_CACHE);
            self.compile_open_files()?;
        }
        Ok(())
    }

    /// clangd compiles the open files whose commands or headers changed when any
    /// of them is saved.
    fn compile_open_files(&self) -> Result<()> {
        let open: Option<String> = lock(&self.documents).keys().next().cloned();
        if let Some(uri) = open.and_then(|path| Url::from_file_path(path).ok()) {
            self.send_to_clangd(
                json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/didSave",
                    "params": { "textDocument": { "uri": uri.as_str() } },
                })
                .to_string()
                .as_bytes(),
            )?;
        }
        Ok(())
    }

    /// Whether clangd's answer is the thing asked about. When it cannot find a
    /// header, it answers with whatever surrounds the name instead.
    fn confirms(&self, location: &Value, name: &str, own: &[Value]) -> bool {
        let line_of = |location: &Value| {
            let path = path_of(location.get("uri")?.as_str()?)?;
            Some((path, location.pointer("/range/start/line")?.as_u64()?))
        };
        let Some((path, line)) = line_of(location) else {
            return false;
        };
        // Names made by a macro are not in the text there.
        if own.iter().any(|own| {
            line_of(own).is_some_and(|(own_path, own_line)| {
                own_line == line && file_key(&own_path) == file_key(&path)
            })
        }) {
            return true;
        }
        let open = lock(&self.documents).get(&path).cloned();
        let text = match open {
            Some(text) => text,
            None => match crate::code_index::read_source(Path::new(&path)) {
                Ok(contents) => Arc::new(String::from_utf8_lossy(&contents).into_owned()),
                Err(_) => return false,
            },
        };
        let character = location
            .pointer("/range/start/character")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        offset_at(&text, line as usize, character as usize)
            .and_then(|offset| text.get(offset..))
            .is_some_and(|text| text.trim_start_matches('~').starts_with(name))
    }

    /// The document and byte offset a request is about.
    fn position(&self, params: &Value) -> Option<(String, Arc<String>, usize)> {
        let path = path_of(params.pointer("/textDocument/uri")?.as_str()?)?;
        let text = lock(&self.documents).get(&path)?.clone();
        let line = params.pointer("/position/line")?.as_u64()? as usize;
        let character = params.pointer("/position/character")?.as_u64()? as usize;
        let offset = offset_at(&text, line, character)?;
        Some((path, text, offset))
    }

    /// Tells clangd its answer is no longer needed. The answer still comes, and
    /// `from_clangd` drops it.
    fn stop_waiting(&self, id: &Value) {
        let message = json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": { "id": id },
        });
        if let Err(error) = self.send_to_clangd(message.to_string().as_bytes()) {
            eprintln!("wu-unreal: cancelling: {error:#}");
        }
    }
}

/// Points clangd's answer at a function's body when clangd, which has only
/// compiled this file, knows no more than its declaration.
fn replace_with_body(
    resolver: &Resolver,
    location: &mut Value,
    name: &str,
    document: &Document,
    token: usize,
) {
    let Some(body) = (|| {
        let path = path_of(location.get("uri")?.as_str()?)?;
        let line = location.pointer("/range/start/line")?.as_u64()? as u32;
        resolver.body_of(name, &path, line)
    })() else {
        return;
    };
    // On the body itself, the declaration is where to go.
    let is_here = body.path == document.path
        && document
            .token(token)
            .is_some_and(|token| token.line == body.symbol.line);
    if !is_here {
        *location = self::location(&body);
    }
}

/// Adds this program's command to the ones clangd says it runs.
fn advertise_command(initialize_answer: &mut Value) {
    let Some(capabilities) = initialize_answer
        .pointer_mut("/result/capabilities")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let provider = capabilities
        .entry("executeCommandProvider")
        .or_insert_with(|| json!({ "commands": [] }));
    if let Some(commands) = provider.get_mut("commands").and_then(Value::as_array_mut) {
        commands.extend([json!(ADD_MODULE_COMMAND), json!(REFRESH_COMMAND)]);
    }
}

/// Whether clangd reports a missing or outdated header that Unreal generates. Only
/// looks for the words, to avoid parsing every message.
fn mentions_outdated_header(body: &[u8]) -> bool {
    let contains = |text: &[u8], wanted: &[u8]| {
        text.windows(wanted.len())
            .any(|candidate| candidate == wanted)
    };
    // clangd writes the method before the contents.
    let start = body.get(..100).unwrap_or(body);
    contains(start, b"textDocument/publishDiagnostics")
        && (contains(body, b".generated.h'") || contains(body, b"'FID_"))
}

/// The file whose diagnostics say that a header Unreal generates is missing or
/// outdated.
fn file_with_outdated_header(diagnostics: &Value) -> Option<String> {
    let params = diagnostics.get("params")?;
    params
        .get("diagnostics")?
        .as_array()?
        .iter()
        .any(|diagnostic| {
            let text = diagnostic.get("message").and_then(Value::as_str);
            let code = diagnostic.get("code").and_then(Value::as_str);
            text.is_some_and(|text| {
                code == Some("pp_file_not_found") && text.contains(".generated.h'")
                    // The names of Unreal's macros hold the line they are on, so
                    // adding a line above a class makes its header outdated.
                    || text.contains("'FID_")
            })
        })
        .then(|| path_of(params.get("uri")?.as_str()?))?
}

/// Whether wu's text is what the file holds. wu keeps the byte order mark and
/// the kind of line ending to itself.
fn is_saved_as(text: &str, contents: &[u8]) -> bool {
    let contents = contents.strip_prefix(b"\xef\xbb\xbf").unwrap_or(contents);
    let without_returns = |bytes: &'_ [u8]| -> Vec<u8> {
        bytes
            .iter()
            .copied()
            .filter(|byte| *byte != b'\r')
            .collect()
    };
    without_returns(text.as_bytes()) == without_returns(contents)
}

pub fn apply_change(text: &mut String, change: &Value) {
    let Some(new_text) = change.get("text").and_then(Value::as_str) else {
        return;
    };
    let offset = |end: &str| {
        let line = change.pointer(&format!("/range/{end}/line"))?.as_u64()?;
        let character = change
            .pointer(&format!("/range/{end}/character"))?
            .as_u64()?;
        Some(offset_at(text, line as usize, character as usize).unwrap_or(text.len()))
    };
    match (offset("start"), offset("end")) {
        (Some(start), Some(end)) if start <= end => text.replace_range(start..end, new_text),
        _ => *text = new_text.to_string(),
    }
}

pub fn path_of(uri: &str) -> Option<String> {
    Some(normalize(&Url::parse(uri).ok()?.to_file_path().ok()?))
}

pub fn range_location(path: &str, line: u32, column: u32, length: u32) -> Value {
    json!({
        "uri": Url::from_file_path(path).map(String::from).unwrap_or_default(),
        "range": {
            "start": { "line": line, "character": column },
            "end": { "line": line, "character": column + length },
        },
    })
}

pub fn location(found: &Found) -> Value {
    let symbol = &found.symbol;
    range_location(
        &found.path,
        symbol.line,
        symbol.column,
        symbol.name.encode_utf16().count() as u32,
    )
}

pub fn symbol_information(found: &Found) -> Value {
    use crate::code_index::scanner::SymbolKind;
    let kind = match found.symbol.kind {
        SymbolKind::Class | SymbolKind::Alias => 5,
        SymbolKind::Struct | SymbolKind::Union => 23,
        SymbolKind::Enum => 10,
        SymbolKind::Enumerator => 22,
        SymbolKind::Function => 12,
        SymbolKind::Method => 6,
        SymbolKind::Field => 8,
        SymbolKind::Variable => 13,
        SymbolKind::Macro => 14,
    };
    json!({
        "name": found.symbol.name,
        "kind": kind,
        "containerName": found.symbol.container,
        "location": location(found),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_edits_in_utf16_positions() {
        let mut text = "int é😀x;\nint y;\n".to_string();
        apply_change(
            &mut text,
            &json!({
                "range": {
                    "start": { "line": 0, "character": 7 },
                    "end": { "line": 1, "character": 4 },
                },
                "text": "z, ",
            }),
        );
        assert_eq!(text, "int é😀z, y;\n");
        apply_change(&mut text, &json!({ "text": "whole" }));
        assert_eq!(text, "whole");
    }

    #[test]
    fn finds_files_with_outdated_headers() {
        let message = |diagnostic: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{{"diagnostics":[{diagnostic}],"uri":"{}"}}}}"#,
                Url::from_file_path(std::env::temp_dir().join("Door.cpp")).unwrap()
            )
        };
        let find = |message: &str| {
            mentions_outdated_header(message.as_bytes())
                .then(|| file_with_outdated_header(&serde_json::from_str(message).unwrap()))
                .flatten()
        };
        let missing = message(
            r#"{"code":"pp_file_not_found","message":"In included file: 'Door.generated.h' file not found"}"#,
        );
        assert!(find(&missing).unwrap().ends_with("/Door.cpp"));
        let moved = message(
            r#"{"code":"unknown_typename","message":"Unknown type name 'FID_Game_Door_h_10_PROLOG'"}"#,
        );
        assert!(find(&moved).is_some());
        for other in [
            r#"{"code":"pp_file_not_found","message":"'Door.h' file not found"}"#,
            r#"{"code":"unknown_typename","message":"unknown type 'Door.generated.h'"}"#,
        ] {
            assert_eq!(find(&message(other)), None);
        }
    }

    #[test]
    fn refreshes_once_for_each_version_of_a_file() {
        let time = |seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        let mut missing = OutdatedHeaders::default();
        assert!(missing.should_refresh("Door.h", time(10)));
        assert!(!missing.should_refresh("Door.h", time(10)));
        // The refresh that is running or done has seen this one.
        missing.refreshed = Some(time(20));
        assert!(!missing.should_refresh("Door.cpp", time(10)));
        assert!(missing.should_refresh("Door.h", time(30)));
    }

    #[test]
    fn compares_text_as_wu_sends_it() {
        assert!(is_saved_as("a\nb\n", b"\xef\xbb\xbfa\r\nb\r\n"));
        assert!(!is_saved_as("a\nb", b"a\r\n"));
    }
}
