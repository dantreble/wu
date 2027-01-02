//! clangd only edits the files it has compiled, which without its background
//! index are the open ones. The index supplies the edits for the rest.

use crate::code_index::resolver::{Document, Resolver, Target};
use crate::code_index::scanner::SymbolKind;
use crate::code_index::{CodeIndex, Reference, file_key, normalize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use url::Url;

/// UnrealHeaderTool expects these names for a function's body and check.
const FUNCTION_SUFFIXES: &[&str] = &["_Implementation", "_Validate"];

pub enum Uses {
    /// Nothing outside clangd's own edit.
    OnlyHere,
    Everywhere {
        certain: Vec<Reference>,
        /// Same name, but the index cannot tell whose it is.
        unsure: usize,
    },
    /// Renaming would have to edit the engine.
    Engine,
    /// Used in other files, but not known as what.
    Unknown,
}

/// `is_private` says that clangd found the declaration in the same `.cpp` file.
pub fn uses(index: &CodeIndex, document: &Document, token: usize, is_private: bool) -> Uses {
    let name = document.name(token);
    if document.is_declared_parameter(token) {
        return Uses::OnlyHere;
    }
    let resolver = Resolver::new(index);
    let target = match resolver.resolve(document, token) {
        Some(Target::Local(_)) => return Uses::OnlyHere,
        Some(Target::Symbols(target)) if !target.is_empty() => target,
        _ => {
            let is_elsewhere = index
                .files_mentioning(name)
                .iter()
                .any(|path| file_key(path) != file_key(&document.path));
            return if is_elsewhere && !is_private {
                Uses::Unknown
            } else {
                Uses::OnlyHere
            };
        }
    };
    let is_member = target
        .iter()
        .any(|found| matches!(found.symbol.kind, SymbolKind::Method | SymbolKind::Field));
    // Without the headers clangd takes a member's definition for its declaration.
    let is_shared_member = is_member
        && target
            .iter()
            .any(|found| file_key(&found.path) != file_key(&document.path));
    if is_private && !is_shared_member {
        return Uses::OnlyHere;
    }
    let in_engine = |path: &str| {
        index
            .indexes
            .iter()
            .skip(1)
            .any(|engine| engine.contains(path))
    };
    // An override has to keep the name of the engine function it overrides.
    let related = if is_member {
        resolver.related_members(name, &target)
    } else {
        target.clone()
    };
    if related.iter().any(|found| in_engine(&found.path)) {
        return Uses::Engine;
    }

    let mut found = index.references_to(document, name, &target);
    if target
        .iter()
        .any(|found| found.symbol.kind == SymbolKind::Method)
    {
        for suffix in FUNCTION_SUFFIXES {
            let name = format!("{name}{suffix}");
            let target = resolver.related_members(&name, &target);
            if !target.is_empty() {
                found.extend(index.references_to(document, &name, &target));
            }
        }
    }
    // The engine cannot use a project's code, so a match there is another's.
    found.retain(|reference| !in_engine(&reference.path));
    let (certain, unsure): (Vec<_>, Vec<_>) = found
        .into_iter()
        .partition(|reference| reference.is_certain);
    Uses::Everywhere {
        certain,
        unsure: unsure.len(),
    }
}

/// Adds `uses` to clangd's edit, in the form clangd chose.
pub fn add_uses(edit: &mut Value, uses: &[Reference], old_name: &str, new_name: &str) {
    let mut done = HashSet::new();
    let mut note = |uri: &str, edits: &Value| {
        let Some(key) = file_of(uri) else { return };
        for edit in edits.as_array().into_iter().flatten() {
            done.insert((
                key.clone(),
                edit.pointer("/range/start/line").and_then(Value::as_u64),
                edit.pointer("/range/start/character")
                    .and_then(Value::as_u64),
            ));
        }
    };
    let uses_document_changes = edit
        .get("documentChanges")
        .is_some_and(|changes| changes.is_array());
    if let Some(changes) = edit.get("documentChanges").and_then(Value::as_array) {
        for change in changes {
            if let Some(uri) = change.pointer("/textDocument/uri").and_then(Value::as_str) {
                note(uri, &change["edits"]);
            }
        }
    } else if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        for (uri, edits) in changes {
            note(uri, edits);
        }
    }

    let length = old_name.encode_utf16().count() as u32;
    let mut added: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for reference in uses {
        let place = (
            file_key(&reference.path),
            Some(u64::from(reference.line)),
            Some(u64::from(reference.column)),
        );
        if done.insert(place) {
            added.entry(&reference.path).or_default().push(json!({
                "range": {
                    "start": { "line": reference.line, "character": reference.column },
                    "end": { "line": reference.line, "character": reference.column + length },
                },
                "newText": new_name,
            }));
        }
    }
    for (path, edits) in added {
        let Ok(uri) = Url::from_file_path(path).map(String::from) else {
            continue;
        };
        if uses_document_changes {
            let Some(changes) = edit["documentChanges"].as_array_mut() else {
                continue;
            };
            let existing = changes.iter_mut().find(|change| {
                change
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                    .and_then(file_of)
                    == Some(file_key(path))
            });
            match existing.and_then(|change| change.get_mut("edits")?.as_array_mut()) {
                Some(existing) => existing.extend(edits),
                None => changes.push(json!({
                    "textDocument": { "uri": uri, "version": null },
                    "edits": edits,
                })),
            }
            continue;
        }
        if !edit["changes"].is_object() {
            edit["changes"] = json!({});
        }
        let Some(changes) = edit["changes"].as_object_mut() else {
            continue;
        };
        let uri = changes
            .keys()
            .find(|existing| file_of(existing) == Some(file_key(path)))
            .cloned()
            .unwrap_or(uri);
        let entry = changes.entry(uri).or_insert_with(|| json!([]));
        if let Some(existing) = entry.as_array_mut() {
            existing.extend(edits);
        }
    }
}

fn file_of(uri: &str) -> Option<String> {
    let path = Url::parse(uri).ok()?.to_file_path().ok()?;
    Some(file_key(&normalize(&path)))
}

pub fn is_header(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_none_or(|extension| {
            !["c", "cc", "cpp", "cxx"]
                .iter()
                .any(|source| source.eq_ignore_ascii_case(extension))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn use_at(path: &str, line: u32, column: u32) -> Reference {
        Reference {
            path: path.into(),
            line,
            column,
            length: 4,
            is_certain: true,
        }
    }

    fn starts(edits: &Value) -> Vec<(u64, u64)> {
        edits
            .as_array()
            .unwrap()
            .iter()
            .map(|edit| {
                let start = &edit["range"]["start"];
                (
                    start["line"].as_u64().unwrap(),
                    start["character"].as_u64().unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn adds_only_what_clangd_left_out() {
        let directory = std::env::temp_dir();
        let path = |name: &str| normalize(&directory.join(name));
        let uri = |name: &str| String::from(Url::from_file_path(directory.join(name)).unwrap());
        let clangd_edits = json!([{
            "range": {
                "start": { "line": 1, "character": 2 },
                "end": { "line": 1, "character": 6 },
            },
            "newText": "Shoot",
        }]);
        let uses = [
            use_at(&path("Gun.cpp"), 1, 2),
            use_at(&path("Gun.cpp"), 7, 0),
            use_at(&path("Gun.h"), 3, 6),
        ];

        let mut edit = json!({ "changes": { uri("Gun.cpp"): clangd_edits } });
        add_uses(&mut edit, &uses, "Fire", "Shoot");
        assert_eq!(starts(&edit["changes"][uri("Gun.cpp")]), [(1, 2), (7, 0)]);
        assert_eq!(starts(&edit["changes"][uri("Gun.h")]), [(3, 6)]);
        assert_eq!(edit["changes"][uri("Gun.h")][0]["newText"], "Shoot");
        assert_eq!(
            edit["changes"][uri("Gun.h")][0]["range"]["end"]["character"],
            10
        );

        let mut edit = json!({ "documentChanges": [{
            "textDocument": { "uri": uri("Gun.cpp"), "version": 4 },
            "edits": clangd_edits,
        }] });
        add_uses(&mut edit, &uses, "Fire", "Shoot");
        let changes = edit["documentChanges"].as_array().unwrap();
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0]["textDocument"]["version"], 4);
        assert_eq!(starts(&changes[0]["edits"]), [(1, 2), (7, 0)]);
        assert_eq!(starts(&changes[1]["edits"]), [(3, 6)]);
    }

    #[test]
    fn recognizes_parameters_of_declarations() {
        let source = "class AFoo { int Size = Other; \
            void Go(const FBar& First, TArray<int> Second = Make(Third), int Fourth = Two * Fifth) const; \
            void Stop(const Sixth); UPROPERTY(Seventh Eighth) int Ninth; }; \
            void AFoo::Go(int Tenth) { Use(int Eleventh); }";
        let document = Document::new("/File.h".into(), source.into());
        let found: Vec<_> = [
            "Size", "First", "Second", "Third", "Fourth", "Fifth", "Sixth", "Eighth", "Ninth",
            "Tenth", "Eleventh",
        ]
        .into_iter()
        .filter(|name| {
            let token = document.token_at(source.find(name).unwrap()).unwrap();
            document.is_declared_parameter(token)
        })
        .collect();
        assert_eq!(found, ["First", "Second", "Fourth"]);
    }
}
