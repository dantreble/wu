//! `wu-unreal lsp`: a small language server that runs next to clangd and adds
//! what clangd lacks for Unreal: completion and hover docs for the
//! specifiers inside `UCLASS(...)`, `UPROPERTY(...)`, `UFUNCTION(...)` and
//! `meta = (...)`, references from Blueprints, and redirects for renamed
//! properties.

use crate::cpp_symbols::{self, Types};
use crate::engine_index;
use crate::project::Project;
use crate::specifiers::{self, Macro, Specifier};
use crate::{blueprint_files, blueprint_results, property_redirects};
use anyhow::{Context as _, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

pub fn serve() -> Result<()> {
    // Wu starts language servers in the project folder.
    let project_dir = std::env::current_dir()?;
    let blueprints = Arc::new(Blueprints::new(project_dir.clone()));
    std::thread::spawn(move || engine_index::watch(&project_dir));

    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut documents: HashMap<String, String> = HashMap::new();

    while let Some(message) = read_message(&mut reader)? {
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);

        let result = match method {
            "initialize" => Some(Ok(json!({
                "capabilities": {
                    "textDocumentSync": 1,
                    "completionProvider": { "triggerCharacters": ["(", ",", " "] },
                    "hoverProvider": true,
                    "referencesProvider": true,
                    "executeCommandProvider": { "commands": [
                        blueprint_results::OPEN_COMMAND,
                        property_redirects::FIND_COMMAND,
                        property_redirects::ADD_COMMAND,
                    ] },
                },
                "serverInfo": { "name": "wu-unreal", "version": env!("CARGO_PKG_VERSION") },
            }))),
            "shutdown" => Some(Ok(Value::Null)),
            "exit" => return Ok(()),
            "textDocument/didOpen" => {
                if let (Some(uri), Some(text)) = (
                    params.pointer("/textDocument/uri").and_then(Value::as_str),
                    params.pointer("/textDocument/text").and_then(Value::as_str),
                ) {
                    documents.insert(uri.to_string(), text.to_string());
                }
                None
            }
            "textDocument/didChange" => {
                // Full sync: the last change holds the whole document.
                if let (Some(uri), Some(text)) = (
                    params.pointer("/textDocument/uri").and_then(Value::as_str),
                    params
                        .get("contentChanges")
                        .and_then(Value::as_array)
                        .and_then(|changes| changes.last())
                        .and_then(|change| change.get("text"))
                        .and_then(Value::as_str),
                ) {
                    documents.insert(uri.to_string(), text.to_string());
                }
                None
            }
            "textDocument/didClose" => {
                if let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) {
                    documents.remove(uri);
                }
                None
            }
            "textDocument/completion" => Some(Ok(with_document(&documents, &params, completion))),
            "textDocument/hover" => Some(Ok(with_document(&documents, &params, hover))),
            "textDocument/references" | "workspace/executeCommand" => {
                // Searching can take a while, and completion must not wait for it.
                let blueprints = blueprints.clone();
                let document = document_position(&documents, &params)
                    .map(|(text, offset)| (text.to_string(), offset));
                let is_search = method == "textDocument/references";
                let id = id.clone();
                std::thread::spawn(move || {
                    let result = if is_search {
                        blueprints.references(document)
                    } else {
                        blueprints.execute(&params)
                    };
                    let response = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    if let Err(error) = write_message(&response) {
                        eprintln!("wu-unreal: {error:#}");
                    }
                });
                None
            }
            _ if id.is_some() => Some(Err(format!("method not supported: {method}"))),
            _ => None,
        };

        if let (Some(id), Some(result)) = (id, result) {
            let response = match result {
                Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                Err(message) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": message },
                }),
            };
            write_message(&response)?;
        }
    }
    Ok(())
}

/// Finds references to C++ symbols in Blueprints, and opens them in Unreal.
struct Blueprints {
    project_dir: PathBuf,
    /// Searches share the files they write.
    searching: Mutex<()>,
    reported_unreadable: AtomicBool,
}

impl Blueprints {
    fn new(project_dir: PathBuf) -> Self {
        Self {
            project_dir,
            searching: Mutex::new(()),
            reported_unreadable: AtomicBool::new(false),
        }
    }

    fn references(&self, document: Option<(String, usize)>) -> Value {
        let Some((text, offset)) = document else {
            return json!([]);
        };
        let _searching = self
            .searching
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match self.find_references(&text, offset) {
            Ok(locations) => Value::Array(locations),
            Err(error) => {
                // As a failed response it would only reach Wu's log.
                show_message(MessageType::Error, &format!("Blueprint usages: {error:#}"));
                json!([])
            }
        }
    }

    fn find_references(&self, text: &str, offset: usize) -> Result<Vec<Value>> {
        // The server also runs in C++ projects that have nothing to do with Unreal.
        let Ok(project) = Project::locate(&self.project_dir) else {
            return Ok(Vec::new());
        };
        let mut types = Types::scan(&project.dir);
        types.add(text);
        let Some(symbol) = cpp_symbols::symbol_at(text, offset, &types) else {
            return Ok(Vec::new());
        };
        let usages = blueprint_files::find(&project.dir, &symbol, &types)?;
        if let Some((package, error)) = usages.unreadable.first()
            && !self.reported_unreadable.swap(true, Ordering::Relaxed)
        {
            show_message(
                MessageType::Warning,
                &format!(
                    "Blueprint usages leave out {} assets that could not be read, such as {package}: {error}",
                    usages.unreadable.len()
                ),
            );
        }
        blueprint_results::locations(&project.dir, &usages.assets)
    }

    fn execute(&self, params: &Value) -> Value {
        let command = params.get("command").and_then(Value::as_str);
        let result = match command {
            Some(property_redirects::FIND_COMMAND) => {
                command_argument(params).map(|renamed| json!(property_redirects::find(&renamed)))
            }
            Some(property_redirects::ADD_COMMAND) => {
                command_argument(params).map(|added| json!(property_redirects::add(&added)))
            }
            Some(blueprint_results::OPEN_COMMAND) => self.open(params).map(|message| {
                if let Some(message) = message {
                    show_message(MessageType::Info, &message);
                }
                Value::Null
            }),
            _ => Err(anyhow!("unknown command {command:?}")),
        };
        result.unwrap_or_else(|error| {
            show_message(MessageType::Error, &format!("{error:#}"));
            Value::Null
        })
    }

    fn open(&self, params: &Value) -> Result<Option<String>> {
        let path = params
            .pointer("/arguments/0/path")
            .and_then(Value::as_str)
            .context("no path given")?;
        let line = params
            .pointer("/arguments/0/line")
            .and_then(Value::as_u64)
            .context("no line given")?;
        let project = Project::locate(&self.project_dir)?;
        blueprint_results::open(&project, Path::new(path), line as usize)
    }
}

fn command_argument<T: DeserializeOwned>(params: &Value) -> Result<T> {
    let argument = params
        .pointer("/arguments/0")
        .context("no argument given")?;
    Ok(T::deserialize(argument)?)
}

#[derive(Clone, Copy)]
enum MessageType {
    Error = 1,
    Warning = 2,
    Info = 3,
}

fn show_message(kind: MessageType, message: &str) {
    let notification = json!({
        "jsonrpc": "2.0",
        "method": "window/showMessage",
        "params": { "type": kind as u8, "message": message },
    });
    if let Err(error) = write_message(&notification) {
        eprintln!("wu-unreal: {error:#}");
    }
}

fn with_document(
    documents: &HashMap<String, String>,
    params: &Value,
    handler: fn(&str, usize) -> Value,
) -> Value {
    match document_position(documents, params) {
        Some((text, offset)) => handler(text, offset),
        None => Value::Null,
    }
}

fn document_position<'a>(
    documents: &'a HashMap<String, String>,
    params: &Value,
) -> Option<(&'a str, usize)> {
    let uri = params.pointer("/textDocument/uri")?.as_str()?;
    let text = documents.get(uri)?;
    let position = |name: &str| params.pointer(name).and_then(Value::as_u64).unwrap_or(0) as usize;
    let offset = offset_at(
        text,
        position("/position/line"),
        position("/position/character"),
    )?;
    Some((text, offset))
}

fn read_message(reader: &mut impl BufRead) -> Result<Option<Value>> {
    let Some(body) = read_body(reader)? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_slice(&body)?))
}

pub fn read_body(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>> {
    let mut length = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            return Ok(None);
        }
        // Some Windows pipes prefix the stream with a UTF-8 byte order mark.
        let header = header.trim_start_matches('\u{feff}').trim_end();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("Content-Length:") {
            length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .context("bad Content-Length")?,
            );
        }
    }
    let Some(length) = length else {
        bail!("message without Content-Length");
    };
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

/// Several threads answer requests, so stdout stays locked for a whole message.
fn write_message(message: &Value) -> Result<()> {
    write_body(&mut std::io::stdout().lock(), &serde_json::to_vec(message)?)
}

pub fn write_body(writer: &mut impl Write, body: &[u8]) -> Result<()> {
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(body)?;
    writer.flush()?;
    Ok(())
}

/// Converts an LSP position (UTF-16 code units) to a byte offset.
pub fn offset_at(text: &str, line: usize, character: usize) -> Option<usize> {
    let mut line_start = 0;
    for _ in 0..line {
        line_start += text[line_start..].find('\n')? + 1;
    }
    let line_text = &text[line_start..];
    let line_end = line_text.find('\n').unwrap_or(line_text.len());
    let mut units = 0;
    for (index, ch) in line_text[..line_end].char_indices() {
        if units >= character {
            return Some(line_start + index);
        }
        units += ch.len_utf16();
    }
    Some(line_start + line_end)
}

/// What kind of specifier list the cursor is in.
#[derive(Debug, PartialEq, Eq)]
pub struct Context {
    pub list: SpecifierList,
    /// Byte offset of the `(` that opens the list.
    pub open: usize,
    /// The cursor follows `Name =`, so a value is expected rather than a specifier.
    pub in_value: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum SpecifierList {
    Macro(Macro),
    MetaKeys(Macro),
}

impl SpecifierList {
    fn specifiers(self) -> &'static [Specifier] {
        match self {
            Self::Macro(kind) => specifiers::for_macro(kind),
            Self::MetaKeys(_) => specifiers::META,
        }
    }

    fn label(self) -> String {
        match self {
            Self::Macro(kind) => format!("{} specifier", macro_name(kind)),
            Self::MetaKeys(kind) => format!("{} metadata", macro_name(kind)),
        }
    }
}

fn macro_name(kind: Macro) -> &'static str {
    match kind {
        Macro::Class => "UCLASS",
        Macro::Struct => "USTRUCT",
        Macro::Enum => "UENUM",
        Macro::Interface => "UINTERFACE",
        Macro::Property => "UPROPERTY",
        Macro::Function => "UFUNCTION",
        Macro::Param => "UPARAM",
        Macro::Meta => "UMETA",
    }
}

/// Scans `text` up to `offset`, skipping comments and string literals, and
/// reports whether the cursor sits directly inside a reflection macro's
/// argument list.
pub fn context_at(text: &str, offset: usize) -> Option<Context> {
    struct Frame {
        name: String,
        open: usize,
    }
    let bytes = text.as_bytes();
    let mut stack: Vec<Frame> = Vec::new();
    let mut last_ident = String::new();
    let mut ident = String::new();
    let mut in_value = false;
    let mut index = 0;

    while index < offset.min(bytes.len()) {
        let byte = bytes[index];
        if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            match text[index..].find('\n') {
                Some(end) if index + end < offset => index += end,
                _ => return None,
            }
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            match text[index + 2..].find("*/") {
                Some(end) if index + 2 + end + 2 <= offset => index += 2 + end + 2,
                _ => return None,
            }
            continue;
        }
        if byte == b'"' || byte == b'\'' {
            let mut cursor = index + 1;
            loop {
                if cursor >= offset {
                    return None; // Inside a literal.
                }
                match bytes[cursor] {
                    b'\\' => cursor += 2,
                    b'\n' => break,
                    current if current == byte => break,
                    _ => cursor += 1,
                }
            }
            index = cursor + 1;
            last_ident.clear();
            continue;
        }

        if byte.is_ascii_alphanumeric() || byte == b'_' {
            ident.push(byte as char);
        } else {
            if !ident.is_empty() {
                last_ident = std::mem::take(&mut ident);
            }
            match byte {
                b'(' => {
                    stack.push(Frame {
                        name: std::mem::take(&mut last_ident),
                        open: index,
                    });
                    in_value = false;
                }
                b')' => {
                    stack.pop();
                    last_ident.clear();
                    in_value = false;
                }
                b',' => {
                    last_ident.clear();
                    in_value = false;
                }
                b'=' => in_value = true,
                b' ' | b'\t' | b'\r' | b'\n' => {}
                _ => last_ident.clear(),
            }
        }
        index += 1;
    }

    let frame = stack.last()?;
    let list = if let Some(kind) = Macro::from_name(&frame.name) {
        SpecifierList::Macro(kind)
    } else if frame.name.eq_ignore_ascii_case("meta") {
        let parent = stack.get(stack.len().checked_sub(2)?)?;
        SpecifierList::MetaKeys(Macro::from_name(&parent.name)?)
    } else {
        return None;
    };
    Some(Context {
        list,
        open: frame.open,
        in_value,
    })
}

fn word_range(text: &str, offset: usize) -> (usize, usize) {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let start = text[..offset]
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_word(*c))
        .last()
        .map_or(offset, |(index, _)| index);
    let end = text[offset..]
        .char_indices()
        .find(|(_, c)| !is_word(*c))
        .map_or(text.len(), |(index, _)| offset + index);
    (start, end)
}

pub fn completion(text: &str, offset: usize) -> Value {
    let (word_start, _) = word_range(text, offset);
    let Some(context) = context_at(text, word_start) else {
        return Value::Null;
    };
    if context.in_value {
        return Value::Null;
    }
    let used: HashSet<&str> = text[context.open..word_start]
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .collect();

    let items: Vec<Value> = context
        .list
        .specifiers()
        .iter()
        .filter(|specifier| !used.contains(specifier.name))
        .map(|specifier| {
            let insert = if specifier.name == "meta" {
                "meta = ($1)".to_string()
            } else if specifier.takes_value {
                format!("{} = \"$1\"", specifier.name)
            } else {
                specifier.name.to_string()
            };
            json!({
                "label": specifier.name,
                "kind": if matches!(context.list, SpecifierList::MetaKeys(_)) { 10 } else { 14 },
                "detail": context.list.label(),
                "documentation": { "kind": "markdown", "value": specifier.doc },
                "insertText": insert,
                "insertTextFormat": 2,
                // Sort ahead of clangd's macro-argument noise.
                "sortText": format!("0{}", specifier.name),
            })
        })
        .collect();
    json!({ "isIncomplete": false, "items": items })
}

pub fn hover(text: &str, offset: usize) -> Value {
    let (start, end) = word_range(text, offset);
    if start == end {
        return Value::Null;
    }
    let word = &text[start..end];
    let Some(context) = context_at(text, start) else {
        return Value::Null;
    };
    let Some(specifier) = context
        .list
        .specifiers()
        .iter()
        .find(|specifier| specifier.name.eq_ignore_ascii_case(word))
    else {
        return Value::Null;
    };
    json!({
        "contents": {
            "kind": "markdown",
            "value": format!("**{}** — {}\n\n{}", specifier.name, context.list.label(), specifier.doc),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(text: &str) -> Vec<String> {
        let offset = text.find('|').unwrap();
        let text = text.replacen('|', "", 1);
        completion(&text, offset)["items"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|item| item["label"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn completes_property_specifiers() {
        let items = labels("UPROPERTY(EditAnywhere, Blue|)\nint32 Health;");
        assert!(items.contains(&"BlueprintReadWrite".to_string()));
        assert!(!items.contains(&"EditAnywhere".to_string()), "already used");
        assert!(!items.contains(&"Server".to_string()), "function-only");
    }

    #[test]
    fn completes_meta_keys_and_function_specifiers() {
        assert!(
            labels("UPROPERTY(EditAnywhere, meta = (Clamp|))").contains(&"ClampMin".to_string())
        );
        assert!(labels("UFUNCTION(|)").contains(&"BlueprintCallable".to_string()));
        assert!(labels("UCLASS(|)").contains(&"Blueprintable".to_string()));
    }

    #[test]
    fn ignores_values_strings_comments_and_plain_calls() {
        assert!(labels("UPROPERTY(Category = |)").is_empty());
        assert!(labels("UPROPERTY(Category = \"Comb|at\")").is_empty());
        assert!(labels("// UPROPERTY(|").is_empty());
        assert!(labels("Foo(|)").is_empty());
        assert!(labels("UPROPERTY(EditAnywhere) int32 X; Foo(|").is_empty());
        assert!(labels("/* UPROPERTY( */ Foo(|").is_empty());
    }

    #[test]
    fn hovers_specifiers() {
        let text = "UFUNCTION(Server, Reliable)\nvoid Fire();";
        let offset = text.find("Reliable").unwrap() + 2;
        let value = hover(text, offset);
        assert!(
            value["contents"]["value"]
                .as_str()
                .unwrap()
                .contains("guaranteed")
        );
        assert!(hover(text, text.find("Fire").unwrap()).is_null());
    }

    #[test]
    fn converts_utf16_positions() {
        let text = "// é😀\nUPROPERTY(";
        assert_eq!(offset_at(text, 0, 3), Some(3));
        assert_eq!(offset_at(text, 0, 4), Some(5));
        assert_eq!(offset_at(text, 1, 10), Some(text.len()));
    }

    #[test]
    fn speaks_lsp_framing() {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let input = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        let mut written = Vec::new();
        write_body(&mut written, body.as_bytes()).unwrap();
        assert_eq!(written, input.as_bytes());
        let mut reader = BufReader::new(input.as_bytes());
        let message = read_message(&mut reader).unwrap().unwrap();
        assert_eq!(message["method"], "initialize");
        assert!(read_message(&mut reader).unwrap().is_none());
    }
}
