//! `wu-unreal shaders`: a language server for finding one's way in shaders. It
//! answers from an index that it reads into memory when it starts, and from the
//! C++ index for parameters that C++ declares.

use crate::clangd_proxy::{apply_change, location, path_of, range_location, symbol_information};
use crate::code_index::resolver::{Document, Target};
use crate::code_index::scanner::{SymbolKind, is_macro_name};
use crate::code_index::shaders::{
    ShaderIndex, cpp_defines, cpp_parameters, include_at, is_shader_file,
};
use crate::code_index::{Found, Reference, file_key, read_source};
use crate::engine;
use crate::index_command;
use crate::lsp::{offset_at, read_body, write_body};
use crate::new_class::engine_from_setup;
use crate::project::Project;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};

const SYMBOL_LIMIT: usize = 200;
/// A hover shows this much of a declaration and of the comment above it.
const HOVER_LINES: usize = 12;
const HOVER_LIMIT: usize = 3;
const WATCH_REGISTRATION: &str = "wu-unreal/watch-shaders";

#[derive(Default)]
struct Server {
    index: RwLock<Option<ShaderIndex>>,
    is_ready: Mutex<bool>,
    became_ready: Condvar,
    documents: Mutex<HashMap<String, Arc<String>>>,
    /// Files whose contents the index has not seen.
    changed: Mutex<HashSet<String>>,
    project: Option<(Project, PathBuf)>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn send(message: &Value) -> Result<()> {
    write_body(&mut std::io::stdout().lock(), &serde_json::to_vec(message)?)
}

/// Where the shaders of a project and its engine are, and the engine's own
/// folder of them. In other projects, the whole folder is searched.
pub fn shader_folders(
    project: Option<&(Project, PathBuf)>,
    directory: &Path,
) -> (Vec<PathBuf>, Option<PathBuf>) {
    let Some((project, engine)) = project else {
        return (vec![directory.to_path_buf()], None);
    };
    let engine = engine.join("Engine");
    let folders = ["Shaders", "Plugins", "Platforms", "Source"]
        .iter()
        .map(|folder| project.dir.join(folder))
        .chain(
            ["Shaders", "Plugins", "Platforms"]
                .iter()
                .map(|folder| engine.join(folder)),
        )
        .filter(|folder| folder.is_dir())
        .collect();
    (folders, Some(engine.join("Shaders")))
}

pub fn serve() -> Result<()> {
    // Wu starts language servers in the project folder.
    let directory = std::env::current_dir()?;
    let project = Project::locate(&directory)
        .and_then(|project| {
            let engine = engine::resolve(&project, None)
                .or_else(|error| engine_from_setup(&project).ok_or(error))?;
            Ok((project, engine.root))
        })
        .inspect_err(|error| eprintln!("wu-unreal: {error:#}"))
        .ok();
    let server = Arc::new(Server {
        project,
        ..Server::default()
    });

    let mut reader = BufReader::new(std::io::stdin());
    while let Some(body) = read_body(&mut reader)? {
        let message: Value = serde_json::from_slice(&body)?;
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            continue;
        };
        let params = message.get("params").unwrap_or(&Value::Null);
        let id = message.get("id");
        match (method, id) {
            ("initialize", Some(id)) => respond(id, &capabilities())?,
            ("shutdown", Some(id)) => respond(id, &Value::Null)?,
            ("exit", _) => return Ok(()),
            ("initialized", _) => {
                watch_files()?;
                let server = server.clone();
                let directory = directory.clone();
                std::thread::spawn(move || server.load(&directory));
            }
            ("textDocument/didOpen" | "textDocument/didChange" | "textDocument/didClose", _) => {
                server.track_document(method, params)
            }
            ("workspace/didChangeWatchedFiles", _) => server.track_files(params),
            (
                "textDocument/definition"
                | "textDocument/references"
                | "textDocument/hover"
                | "workspace/symbol",
                Some(_),
            ) => {
                let server = server.clone();
                std::thread::spawn(move || {
                    let text = |name| message.get(name).and_then(Value::as_str).unwrap_or("");
                    let params = message.get("params").unwrap_or(&Value::Null);
                    let answer = server.answer(text("method"), params);
                    let id = message.get("id").unwrap_or(&Value::Null);
                    if let Err(error) = respond(id, &answer.unwrap_or(Value::Null)) {
                        eprintln!("wu-unreal: {error:#}");
                    }
                });
            }
            (_, Some(id)) => send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not supported: {method}") },
            }))?,
            _ => {}
        }
    }
    Ok(())
}

fn respond(id: &Value, result: &Value) -> Result<()> {
    send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn capabilities() -> Value {
    json!({
        "capabilities": {
            "textDocumentSync": 2,
            "definitionProvider": true,
            "referencesProvider": true,
            "hoverProvider": true,
            "workspaceSymbolProvider": true,
        },
        "serverInfo": { "name": "wu-unreal shaders", "version": env!("CARGO_PKG_VERSION") },
    })
}

/// Asks wu to report files changed by other programs, such as git.
fn watch_files() -> Result<()> {
    send(&json!({
        "jsonrpc": "2.0",
        "id": WATCH_REGISTRATION,
        "method": "client/registerCapability",
        "params": { "registrations": [{
            "id": WATCH_REGISTRATION,
            "method": "workspace/didChangeWatchedFiles",
            "registerOptions": { "watchers": [
                { "globPattern": "**/*.{usf,ush,hlsl,hlsli}" },
                { "globPattern": "**/Shaders/**/*.h" },
            ] },
        }] },
    }))
}

impl Server {
    fn load(&self, directory: &Path) {
        let (folders, engine_shaders) = shader_folders(self.project.as_ref(), directory);
        let index = ShaderIndex::build(folders, engine_shaders.as_deref());
        eprintln!("wu-unreal: indexed {} shaders", index.file_count());
        // Unsaved text takes the place of what was read from disk.
        let open: Vec<String> = lock(&self.documents).keys().cloned().collect();
        lock(&self.changed).extend(open);
        *self.index.write().unwrap_or_else(PoisonError::into_inner) = Some(index);
        *lock(&self.is_ready) = true;
        self.became_ready.notify_all();
    }

    fn track_document(&self, method: &str, params: &Value) {
        let Some(path) = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .and_then(path_of)
        else {
            return;
        };
        let mut documents = lock(&self.documents);
        match method {
            "textDocument/didOpen" => {
                let text = params.pointer("/textDocument/text").and_then(Value::as_str);
                documents.insert(path.clone(), Arc::new(text.unwrap_or("").to_string()));
            }
            "textDocument/didChange" => {
                if let Some(text) = documents.get_mut(&path) {
                    let changes = params.get("contentChanges").and_then(Value::as_array);
                    for change in changes.into_iter().flatten() {
                        apply_change(Arc::make_mut(text), change);
                    }
                }
            }
            _ => {
                documents.remove(&path);
            }
        }
        lock(&self.changed).insert(path);
    }

    fn track_files(&self, params: &Value) {
        let changes = params.get("changes").and_then(Value::as_array);
        let paths = changes
            .into_iter()
            .flatten()
            .filter_map(|change| path_of(change.get("uri")?.as_str()?))
            .filter(|path| is_shader_file(path));
        lock(&self.changed).extend(paths);
    }

    /// The text of a file as it is in wu, or else on disk.
    fn read(&self, path: &str) -> Option<Vec<u8>> {
        let open = lock(&self.documents).get(path).cloned();
        match open {
            Some(text) => Some(text.as_bytes().to_vec()),
            None => read_source(Path::new(path)).ok(),
        }
    }

    /// Waits for the index, gives it the current text of edited files, then
    /// runs `query`.
    fn with_index<T>(&self, query: impl FnOnce(&ShaderIndex) -> T) -> Option<T> {
        let ready = self
            .became_ready
            .wait_while(lock(&self.is_ready), |is_ready| !*is_ready);
        drop(ready.unwrap_or_else(PoisonError::into_inner));
        let changed: Vec<String> = lock(&self.changed).drain().collect();
        if !changed.is_empty() {
            let changes = changed
                .into_iter()
                .map(|path| {
                    let contents = self.read(&path);
                    (path, contents)
                })
                .collect();
            let mut index = self.index.write().unwrap_or_else(PoisonError::into_inner);
            index.as_mut()?.update_files(changes);
        }
        let index = self.index.read().unwrap_or_else(PoisonError::into_inner);
        index.as_ref().map(query)
    }

    fn answer(&self, method: &str, params: &Value) -> Option<Value> {
        if method == "workspace/symbol" {
            let query = params.get("query")?.as_str()?;
            let found = self.with_index(|index| index.search(query, SYMBOL_LIMIT))?;
            return Some(found.iter().map(symbol_information).collect());
        }
        let path = path_of(params.pointer("/textDocument/uri")?.as_str()?)?;
        let text = lock(&self.documents).get(&path)?.clone();
        let line = params.pointer("/position/line")?.as_u64()? as usize;
        let character = params.pointer("/position/character")?.as_u64()? as usize;
        let offset = offset_at(&text, line, character)?;
        if let Some(include) = include_at(&text, offset) {
            if method != "textDocument/definition" {
                return None;
            }
            let file = self.with_index(|index| index.included_file(&path, include))??;
            return Some(json!([range_location(&file, 0, 0, 0)]));
        }
        let document = Document::shader(path.into(), text.as_bytes().to_vec());
        let token = document.token_at(offset)?;
        match method {
            "textDocument/definition" => match self.definitions(&document, token)? {
                Definition::Shader(found) => Some(found.iter().map(location).collect()),
                Definition::Place(places) => Some(places.iter().map(reference_location).collect()),
            },
            "textDocument/references" => {
                let found = self.with_index(|index| {
                    index.references(&document, token, |path| self.read(path))
                })?;
                Some(found.iter().map(reference_location).collect())
            }
            _ => self.hover(&document, token),
        }
    }

    fn definitions(&self, document: &Document, token: usize) -> Option<Definition> {
        let here = document.location(token)?;
        let buffer = document.object_of(token);
        // `View` and other uniform buffers are only declared in C++, and a shader's
        // struct may well have a field of the same name.
        let is_cpp_buffer = buffer.is_some_and(|object| {
            self.with_index(|index| index.definitions(document, object))
                .flatten()
                .is_none()
        });
        let cpp = || {
            let (project, engine) = self.project.as_ref()?;
            let index = index_command::open(project, engine)
                .inspect_err(|error| eprintln!("wu-unreal: {error:#}"))
                .ok()?;
            let buffer = buffer.map(|object| document.name(object));
            let name = document.name(token);
            let mut found = cpp_parameters(&index, &document.path, name, buffer);
            if found.is_empty() && buffer.is_none() && is_macro_name(name) {
                found = cpp_defines(&index, &document.path, name);
            }
            (!found.is_empty()).then_some(Definition::Place(found))
        };
        if is_cpp_buffer && let Some(found) = cpp() {
            return Some(found);
        }
        let found = self
            .with_index(|index| index.definitions(document, token))
            .flatten();
        match found {
            Some(Target::Local(declaration)) => {
                Some(Definition::Place(vec![document.location(declaration)?]))
            }
            Some(Target::Symbols(found)) => {
                // On a shader's own variable, the C++ that sets it is next.
                let is_here = found.iter().all(|found| {
                    found.symbol.kind == SymbolKind::Variable
                        && found.path == document.path
                        && found.symbol.line == here.line
                });
                if is_here && let Some(found) = cpp() {
                    return Some(found);
                }
                Some(Definition::Shader(found))
            }
            None if is_cpp_buffer => None,
            None => cpp(),
        }
    }

    fn hover(&self, document: &Document, token: usize) -> Option<Value> {
        let places: Vec<(Arc<str>, u32)> = match self.definitions(document, token)? {
            Definition::Shader(found) => found
                .iter()
                .map(|found| (found.path.clone(), found.symbol.line))
                .collect(),
            Definition::Place(places) => places
                .into_iter()
                .map(|place| (place.path, place.line))
                .collect(),
        };
        let mut parts: Vec<String> = Vec::new();
        for (path, line) in places.iter().take(HOVER_LIMIT) {
            let Some(source) = self.read(path) else {
                continue;
            };
            let Some(declaration) = declaration_at(&String::from_utf8_lossy(&source), *line) else {
                continue;
            };
            let mut part = format!("```hlsl\n{declaration}\n```");
            if file_key(path) != file_key(&document.path) {
                let name = path.rsplit('/').next().unwrap_or(path);
                part.push_str(&format!("\n\n{name}"));
            }
            if !parts.contains(&part) {
                parts.push(part);
            }
        }
        (!parts.is_empty()).then(
            || json!({ "contents": { "kind": "markdown", "value": parts.join("\n\n---\n\n") } }),
        )
    }
}

enum Definition {
    Shader(Vec<Found>),
    Place(Vec<Reference>),
}

fn reference_location(reference: &Reference) -> Value {
    range_location(
        &reference.path,
        reference.line,
        reference.column,
        reference.length,
    )
}

/// A declaration without its body, and the comment above it.
fn declaration_at(text: &str, line: u32) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let line = line as usize;
    let first = lines.get(line)?;
    let comment_start = (line.saturating_sub(HOVER_LINES)..line)
        .rev()
        .take_while(|index| lines[*index].trim_start().starts_with("//"))
        .last()
        .unwrap_or(line);
    let is_macro = first.trim_start().starts_with('#');
    let is_type = ["struct", "class", "enum", "cbuffer"]
        .iter()
        .any(|keyword| first.trim_start().starts_with(keyword));
    let mut end = line;
    for (index, text) in lines.iter().enumerate().skip(line).take(HOVER_LINES) {
        end = index;
        let is_last = if is_macro {
            !text.trim_end().ends_with('\\')
        } else if is_type {
            text.trim_start().starts_with('}') || text.contains(';') && index == line
        } else if text.trim_start().starts_with('{') {
            end = index.saturating_sub(1).max(line);
            true
        } else {
            text.contains([';', '{'])
        };
        if is_last {
            break;
        }
    }
    let shown = &lines[comment_start..=end];
    let indent = shown
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    Some(
        shown
            .iter()
            .map(|line| line.get(indent..).unwrap_or("").trim_end())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}
