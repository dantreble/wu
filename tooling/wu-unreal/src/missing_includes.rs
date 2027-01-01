//! Includes for names a file uses without including their header: as quick
//! fixes on clangd's errors, and as completions. clangd only offers these for
//! headers its own index knows, and that index is off when wu's is used.

use crate::code_index::resolver::Document;
use crate::code_index::scanner::{DEFINITION, SymbolKind, Token, TokenKind};
use crate::code_index::{CodeIndex, Found, file_key};
use crate::lsp::offset_at;
use crate::modules::Modules;
use serde_json::{Value, json};
use std::collections::HashSet;

/// Shorter names match too much of the engine to be useful.
pub const SHORTEST_COMPLETION: usize = 3;
const COMPLETION_LIMIT: usize = 50;
const FIX_LIMIT: usize = 5;

pub const ADD_MODULE_COMMAND: &str = "wu-unreal.addModule";

/// Parts of clangd's codes for errors that a missing include can cause.
const MISSING_CODES: &[&str] = &[
    "unknown_typename",
    "undeclared",
    "incomplete",
    "no_template",
    "typename_nested_not_found",
    "expected_class_name",
    "func_def_incomplete_result",
];

/// One header that would declare a missing name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub header: String,
    /// As written between the quotes of the `#include`.
    pub include: String,
}

/// The include lines at the top of a file, before any code.
pub struct Includes {
    lines: Vec<IncludeLine>,
    /// Where an include goes when there is none yet.
    fallback_line: u32,
}

struct IncludeLine {
    path: String,
    line: u32,
    depth: usize,
}

impl IncludeLine {
    fn is_generated(&self) -> bool {
        self.path.to_ascii_lowercase().ends_with(".generated.h")
    }
}

impl Includes {
    pub fn of(document: &Document) -> Self {
        let source = &document.source;
        let code_line = document
            .token(0)
            .filter(|_| !document.is_directive(0))
            .map_or(u32::MAX, |token| token.line);
        let mut lines = Vec::new();
        let mut fallback_line = 0;
        let mut depth = 0usize;
        let mut previous_line = None;
        for (index, token) in document.directives().iter().enumerate() {
            let is_first = previous_line.replace(token.line) != Some(token.line);
            if !is_first || token.line >= code_line {
                continue;
            }
            let following = document.directives().get(index + 1);
            match token.text(source) {
                "if" | "ifdef" | "ifndef" => depth += 1,
                "endif" => depth = depth.saturating_sub(1),
                "pragma" if following.is_some_and(|token| token.text(source) == "once") => {
                    fallback_line = token.line + 1;
                }
                // The macro of an include guard.
                "define" if depth == 1 && lines.is_empty() && fallback_line == 0 => {
                    fallback_line = token.line + 1;
                }
                "include" => {
                    if let Some(path) = following
                        .filter(|following| following.line == token.line)
                        .and_then(|following| included_path(source, following))
                    {
                        lines.push(IncludeLine {
                            path,
                            line: token.line,
                            depth,
                        });
                    }
                }
                _ => {}
            }
        }
        if fallback_line == 0 {
            fallback_line = first_line_after_comment(source);
        }
        Self {
            lines,
            fallback_line,
        }
    }

    pub fn contains(&self, include: &str) -> bool {
        let file_name = |path: &str| path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
        let wanted = file_name(include);
        self.lines
            .iter()
            .any(|line| file_name(&line.path) == wanted)
    }

    /// The edit that adds `#include "include"`, after the other includes but
    /// before the generated header, which Unreal requires to be last.
    pub fn insertion(&self, document: &Document, include: &str) -> Value {
        let generated = self.lines.iter().find(|line| line.is_generated());
        let before_generated = || {
            self.lines
                .iter()
                .take_while(|line| !line.is_generated())
                .collect::<Vec<_>>()
        };
        let usual = before_generated();
        // Not inside an `#if` that only wraps some of the includes.
        let depth = usual.iter().map(|line| line.depth).min();
        let line = usual
            .iter()
            .rev()
            .find(|line| Some(line.depth) == depth)
            .map(|line| line.line + 1)
            .or_else(|| generated.map(|line| line.line))
            .unwrap_or(self.fallback_line);
        let source = &document.source;
        let line_ending = if source.windows(2).any(|pair| pair == b"\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let line_count = source.iter().filter(|byte| **byte == b'\n').count() as u32;
        // Past the end of a file whose last line has no line ending.
        let (position, text) = if line > line_count {
            let last_line = source.rsplit(|byte| *byte == b'\n').next().unwrap_or(&[]);
            let character = String::from_utf8_lossy(last_line).encode_utf16().count();
            (
                json!({ "line": line_count, "character": character }),
                format!("{line_ending}#include \"{include}\""),
            )
        } else {
            (
                json!({ "line": line, "character": 0 }),
                format!("#include \"{include}\"{line_ending}"),
            )
        };
        json!({ "range": { "start": position, "end": position }, "newText": text })
    }
}

/// The edit that includes `include`, unless `document` already does.
pub fn include_edit(document: &Document, include: &str) -> Option<Value> {
    let includes = Includes::of(document);
    (!includes.contains(include)).then(|| includes.insertion(document, include))
}

fn included_path(source: &[u8], token: &Token) -> Option<String> {
    let rest = source.get(token.start..)?;
    let close = match rest.first()? {
        b'"' => b'"',
        b'<' => b'>',
        // A macro that expands to a path.
        _ => return None,
    };
    let length = rest[1..].iter().position(|byte| *byte == close)?;
    let path = std::str::from_utf8(&rest[1..1 + length]).ok()?;
    (!path.contains('\n')).then(|| path.replace('\\', "/"))
}

/// Past the copyright comment, and the blank line that follows it.
fn first_line_after_comment(source: &[u8]) -> u32 {
    let mut line = 0;
    let mut in_block = false;
    let mut saw_comment = false;
    for text in source.split_inclusive(|byte| *byte == b'\n') {
        let text = String::from_utf8_lossy(text);
        let text = text.trim_start_matches('\u{feff}').trim();
        if in_block || text.starts_with("/*") {
            saw_comment = true;
            in_block = !text.contains("*/");
        } else if text.starts_with("//") {
            saw_comment = true;
        } else {
            return line + u32::from(saw_comment && text.is_empty());
        }
        line += 1;
    }
    line
}

/// A name as an error or the code gives it.
#[derive(Debug, PartialEq, Eq)]
struct MissingName {
    /// `UE::Math` in `UE::Math::TVector`, or empty.
    qualifier: String,
    name: String,
}

impl MissingName {
    fn parse(text: &str) -> Option<Self> {
        let text = text
            .trim()
            .trim_start_matches("const ")
            .trim_start_matches("class ")
            .trim_start_matches("struct ")
            .trim_start_matches("enum ");
        let end = text
            .find(|character: char| {
                !character.is_alphanumeric() && character != '_' && character != ':'
            })
            .unwrap_or(text.len());
        let (qualifier, name) = text[..end].rsplit_once("::").unwrap_or(("", &text[..end]));
        let starts_name = |character: char| character.is_alphabetic() || character == '_';
        name.starts_with(starts_name).then(|| Self {
            qualifier: qualifier.to_string(),
            name: name.to_string(),
        })
    }

    fn at(document: &Document, index: usize) -> Option<Self> {
        let mut name = Self::parse(document.name(index))?;
        let mut parts = Vec::new();
        let mut index = index;
        while let Some(before) = index.checked_sub(2)
            && document.token(index - 1)?.kind == TokenKind::PathSeparator
            && document.token(before)?.is_identifier()
        {
            parts.insert(0, document.name(before));
            index = before;
        }
        name.qualifier = parts.join("::");
        Some(name)
    }

    fn is(&self, found: &Found) -> bool {
        let container = found.symbol.container.as_str();
        container == self.qualifier
            || (!self.qualifier.is_empty()
                && container
                    .strip_suffix(self.qualifier.as_str())
                    .is_some_and(|outer| outer.ends_with("::")))
    }
}

/// The names that the errors in a code action request say are missing.
fn missing_names(document: &Document, diagnostics: &[Value]) -> Vec<MissingName> {
    let text = String::from_utf8_lossy(&document.source);
    let mut names: Vec<MissingName> = Vec::new();
    for diagnostic in diagnostics {
        let code = diagnostic
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !MISSING_CODES.iter().any(|missing| code.contains(missing)) {
            continue;
        }
        let at_error = || {
            let start = diagnostic.pointer("/range/start")?;
            let line = start.get("line")?.as_u64()? as usize;
            let character = start.get("character")?.as_u64()? as usize;
            let token = document.token_at(offset_at(&text, line, character)?)?;
            MissingName::at(document, token)
        };
        let message = diagnostic
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // Later lines are notes, which name other things too.
        let quoted = message
            .lines()
            .next()
            .unwrap_or_default()
            .split('\'')
            .skip(1)
            .step_by(2)
            .filter_map(MissingName::parse);
        let at_error = at_error();
        for mut name in quoted {
            // The message leaves out the qualifier that the code has.
            if let Some(at_error) = &at_error
                && at_error.name == name.name
                && name.qualifier.is_empty()
            {
                name.qualifier.clone_from(&at_error.qualifier);
            }
            if !names.contains(&name) {
                names.push(name);
            }
        }
        // `expected class name` does not say which.
        if !message.contains('\'')
            && let Some(name) = at_error
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    names
}

fn is_header(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        ["h", "hh", "hpp", "hxx"]
            .iter()
            .any(|known| known.eq_ignore_ascii_case(extension))
    })
}

fn declares_type(found: &Found) -> bool {
    let symbol = &found.symbol;
    symbol.kind == SymbolKind::Alias || symbol.kind.is_type() && symbol.flags & DEFINITION != 0
}

fn candidate(modules: &mut Modules, document: &Document, found: &Found) -> Option<Candidate> {
    header_candidate(modules, document, &found.path)
}

/// How `document` would include `header`.
pub fn header_candidate(
    modules: &mut Modules,
    document: &Document,
    header: &str,
) -> Option<Candidate> {
    if !is_header(header) || file_key(header) == file_key(&document.path) {
        return None;
    }
    let owner = modules.containing(header)?;
    let is_own = modules.containing(&document.path).as_ref() == Some(&owner);
    let include = owner.include_path(header, is_own)?;
    Some(Candidate {
        header: header.to_string(),
        include: include.to_string(),
    })
}

/// The headers that `#include` lines name but clangd cannot find, usually
/// because the project does not depend on their module.
fn unresolved_includes(
    index: &CodeIndex,
    modules: &mut Modules,
    document: &Document,
    diagnostics: &[Value],
) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    for diagnostic in diagnostics {
        let include = diagnostic
            .get("code")
            .and_then(Value::as_str)
            .filter(|code| code.contains("file_not_found"))
            .and_then(|_| diagnostic.get("message")?.as_str()?.split('\'').nth(1));
        let Some(include) = include else {
            continue;
        };
        let include = include.replace('\\', "/");
        let headers = index.files_ending_with(&include);
        candidates.extend(
            headers
                .iter()
                .filter_map(|header| header_candidate(modules, document, header))
                .filter(|candidate| candidate.include.eq_ignore_ascii_case(&include))
                .take(FIX_LIMIT),
        );
    }
    candidates
}

/// The headers that would fix the errors in a code action request, best first.
pub fn candidates(
    index: &CodeIndex,
    modules: &mut Modules,
    document: &Document,
    diagnostics: &[Value],
) -> Vec<Candidate> {
    let mut candidates = unresolved_includes(index, modules, document, diagnostics);
    for name in missing_names(document, diagnostics) {
        let mut found = index.symbols_named(&name.name);
        found.retain(|found| name.is(found));
        let has_type = found.iter().any(declares_type);
        found.retain(|found| {
            if has_type {
                declares_type(found)
            } else {
                matches!(
                    found.symbol.kind,
                    SymbolKind::Macro | SymbolKind::Function | SymbolKind::Variable
                )
            }
        });
        let mut seen = HashSet::new();
        candidates.extend(
            found
                .iter()
                .filter_map(|found| candidate(modules, document, found))
                .filter(|candidate| seen.insert(file_key(&candidate.header)))
                .take(FIX_LIMIT),
        );
    }
    let mut seen = HashSet::new();
    candidates.retain(|candidate| seen.insert(candidate.include.clone()));
    candidates
}

/// Quick fixes that make each candidate's header available. `plan` says what
/// has to change in the project's files first; those fixes run as a command,
/// so that the files are saved and the project can be refreshed.
pub fn quick_fixes(
    document: &Document,
    uri: &str,
    candidates: &[Candidate],
    diagnostics: &[Value],
    mut plan: impl FnMut(&Candidate) -> Option<String>,
) -> Vec<Value> {
    let includes = Includes::of(document);
    let mut ready = Vec::new();
    let mut planned = Vec::new();
    for candidate in candidates {
        let include = (!includes.contains(&candidate.include))
            .then(|| format!("Include \"{}\"", candidate.include));
        match (include, plan(candidate)) {
            (None, None) => {}
            (Some(title), None) => {
                let edit = includes.insertion(document, &candidate.include);
                ready.push(json!({
                    "title": title,
                    "kind": "quickfix",
                    "diagnostics": diagnostics,
                    "edit": { "changes": { uri: [edit] } },
                }));
            }
            (include, Some(description)) => {
                let title = match include {
                    Some(include) => format!("{include} and {description}"),
                    None => description.replacen("add", "Add", 1),
                };
                planned.push(json!({
                    "title": title,
                    "kind": "quickfix",
                    "diagnostics": diagnostics,
                    "command": {
                        "title": title,
                        "command": ADD_MODULE_COMMAND,
                        "arguments": [{ "uri": uri, "header": candidate.header }],
                    },
                }));
            }
        }
    }
    ready.append(&mut planned);
    ready
}

/// Adds quick fixes to clangd's answer, leaving out includes it offers itself.
pub fn add_quick_fixes(answer: &mut Value, fixes: Vec<Value>) {
    if fixes.is_empty() {
        return;
    }
    if !answer.get("result").is_some_and(Value::is_array) {
        *answer = json!({ "result": [] });
    }
    let Some(actions) = answer.get_mut("result").and_then(Value::as_array_mut) else {
        return;
    };
    let offered: Vec<String> = actions
        .iter()
        .filter_map(|action| action.get("title")?.as_str().map(str::to_string))
        .collect();
    let (position, _) = actions
        .iter()
        .enumerate()
        .find(|(_, action)| action.get("kind").and_then(Value::as_str) != Some("quickfix"))
        .unwrap_or((actions.len(), &Value::Null));
    let new = fixes.into_iter().filter(|fix| {
        let title = fix.get("title").and_then(Value::as_str).unwrap_or_default();
        !offered.iter().any(|offered| offered.starts_with(title))
    });
    actions.splice(position..position, new);
}

/// What is being typed where a type's name could go.
pub struct Typed {
    pub prefix: String,
    line: u32,
    start: u32,
    end: u32,
}

pub fn typed_name(document: &Document, offset: usize) -> Option<Typed> {
    let index = document.token_at(offset)?;
    let token = document.token(index)?;
    // Not a preprocessor line, a member, or a name in some other scope.
    if document.is_directive(index)
        || index.checked_sub(1).is_some_and(|before| {
            document.token(before).is_some_and(|token| {
                token.is(b'.') || matches!(token.kind, TokenKind::Arrow | TokenKind::PathSeparator)
            })
        })
    {
        return None;
    }
    let prefix = std::str::from_utf8(document.source.get(token.start..offset)?).ok()?;
    let column = |offset| crate::code_index::scanner::column_at(&document.source, offset);
    Some(Typed {
        prefix: prefix.to_string(),
        line: token.line,
        start: column(token.start),
        end: column(offset),
    })
}

/// Types to complete a name with, and whether more of them match.
pub fn completions(
    index: &CodeIndex,
    modules: &mut Modules,
    document: &Document,
    typed: &Typed,
) -> (Vec<Value>, bool) {
    let (found, is_cut_short) = index.types_starting_with(&typed.prefix, COMPLETION_LIMIT);
    let includes = Includes::of(document);
    let mut seen = HashSet::new();
    let items = found
        .iter()
        .filter(|found| declares_type(found))
        .filter_map(|found| Some((found, candidate(modules, document, found)?)))
        .filter(|(found, candidate)| {
            seen.insert((found.symbol.name.clone(), candidate.include.clone()))
        })
        .map(|(found, candidate)| {
            let name = &found.symbol.name;
            let edits = if includes.contains(&candidate.include) {
                Vec::new()
            } else {
                vec![includes.insertion(document, &candidate.include)]
            };
            json!({
                "label": name,
                "labelDetails": { "description": candidate.include },
                "detail": format!("Includes \"{}\"", candidate.include),
                "kind": match found.symbol.kind {
                    SymbolKind::Struct | SymbolKind::Union => 22,
                    SymbolKind::Enum => 13,
                    _ => 7,
                },
                "filterText": name,
                // After everything clangd knows, which needs no include.
                "sortText": format!("~{name}"),
                "insertTextFormat": 1,
                "textEdit": {
                    "range": {
                        "start": { "line": typed.line, "character": typed.start },
                        "end": { "line": typed.line, "character": typed.end },
                    },
                    "newText": name,
                },
                "additionalTextEdits": edits,
            })
        })
        .collect();
    (items, is_cut_short)
}

/// Adds completions to clangd's answer, leaving out names it already lists.
pub fn add_completions(answer: &mut Value, prefix: &str, items: Vec<Value>, is_cut_short: bool) {
    let result = answer.get_mut("result").map(Value::take);
    let (mut listed, mut is_incomplete) = match result {
        Some(Value::Array(items)) => (items, false),
        Some(Value::Object(mut list)) => (
            list.remove("items")
                .and_then(|items| match items {
                    Value::Array(items) => Some(items),
                    _ => None,
                })
                .unwrap_or_default(),
            list.get("isIncomplete").and_then(Value::as_bool) == Some(true),
        ),
        _ => (Vec::new(), false),
    };
    for item in &mut listed {
        leave_out_system_headers(item);
    }
    let names: HashSet<String> = listed
        .iter()
        .filter_map(|item| completed_name(item).map(str::to_string))
        .collect();
    // When clangd leaves out that many good matches, some of ours could be
    // among them, and need no include.
    let prefix = prefix.to_ascii_lowercase();
    let good_matches = names
        .iter()
        .filter(|name| name.to_ascii_lowercase().starts_with(&prefix))
        .count();
    if !(is_incomplete && good_matches >= COMPLETION_LIMIT) {
        listed.extend(items.into_iter().filter(|item| {
            item.get("label")
                .and_then(Value::as_str)
                .is_some_and(|name| !names.contains(name))
        }));
    }
    is_incomplete |= is_cut_short;
    answer["result"] = json!({ "isIncomplete": is_incomplete, "items": listed });
}

fn completed_name(item: &Value) -> Option<&str> {
    let name = item.get("filterText").or_else(|| item.get("label"))?;
    Some(name.as_str()?.trim_start_matches(['•', ' ']))
}

/// clangd includes whichever header it saw a class in, even if that one only
/// forward declares it. This includes the header with the definition instead.
pub fn include_definitions(
    index: &CodeIndex,
    modules: &mut Modules,
    document: &Document,
    answer: &mut Value,
) {
    let items = match answer.get_mut("result") {
        Some(Value::Array(items)) => items,
        Some(Value::Object(list)) => match list.get_mut("items") {
            Some(Value::Array(items)) => items,
            _ => return,
        },
        _ => return,
    };
    let includes = Includes::of(document);
    for item in items {
        // A class, struct or enum: a constructor or function can share the name.
        let is_type = matches!(item.get("kind").and_then(Value::as_u64), Some(7 | 13 | 22));
        let adds_include = item
            .get("additionalTextEdits")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|edit| edit.get("newText")?.as_str())
            .any(|text| text.trim_start().starts_with("#include"));
        // The label has the namespace too, if there is one.
        let name = item
            .get("label")
            .and_then(Value::as_str)
            .map(|label| label.trim_start_matches(['•', ' ']));
        let Some(name) = name.filter(|_| is_type && adds_include) else {
            continue;
        };
        let mut candidates: Vec<Candidate> = index
            .symbols_named(name)
            .iter()
            .filter(|found| found.symbol.container.is_empty() && declares_type(found))
            .filter_map(|found| candidate(modules, document, found))
            .collect();
        candidates.sort_by(|left, right| left.include.cmp(&right.include));
        candidates.dedup_by(|left, right| left.include == right.include);
        // With several to choose from, clangd's may be the right one.
        let [candidate] = candidates.as_slice() else {
            continue;
        };
        item["additionalTextEdits"] = if includes.contains(&candidate.include) {
            json!([])
        } else {
            json!([includes.insertion(document, &candidate.include)])
        };
        item["detail"] = json!(format!("Includes \"{}\"", candidate.include));
        item["labelDetails"] = json!({ "description": candidate.include });
    }
}

/// clangd offers `<algorithm>` for `min`, which is not what Unreal code wants.
fn leave_out_system_headers(item: &mut Value) {
    if let Some(edits) = item
        .get_mut("additionalTextEdits")
        .and_then(Value::as_array_mut)
    {
        edits.retain(|edit| {
            !edit
                .get("newText")
                .and_then(Value::as_str)
                .is_some_and(|text| text.trim_start().starts_with("#include <"))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_index::Index;
    use crate::code_index::normalize;
    use std::fs;
    use std::path::Path;

    fn document(text: &str) -> Document {
        Document::new("/File.cpp".into(), text.into())
    }

    /// `text` with the include added.
    fn including(text: &str, include: &str) -> String {
        let document = document(text);
        let edit = Includes::of(&document).insertion(&document, include);
        let line = edit["range"]["start"]["line"].as_u64().unwrap() as usize;
        let character = edit["range"]["start"]["character"].as_u64().unwrap() as usize;
        let mut text = text.to_string();
        let offset = offset_at(&text, line, character).unwrap();
        text.insert_str(offset, edit["newText"].as_str().unwrap());
        text
    }

    #[test]
    fn places_the_include() {
        for (before, after) in [
            (
                "#include \"A.h\"\n#include \"B.h\"\n\nvoid F();\n#include \"A.inl\"\n",
                "#include \"A.h\"\n#include \"B.h\"\n#include \"N.h\"\n\nvoid F();\n#include \"A.inl\"\n",
            ),
            (
                "#pragma once\n\n#include \"A.h\"\n#include \"X.generated.h\"\n\nclass X {};\n",
                "#pragma once\n\n#include \"A.h\"\n#include \"N.h\"\n#include \"X.generated.h\"\n\nclass X {};\n",
            ),
            (
                "#pragma once\n#include \"X.generated.h\"\n",
                "#pragma once\n#include \"N.h\"\n#include \"X.generated.h\"\n",
            ),
            (
                "#include \"A.h\"\n#if WITH_EDITOR\n#include \"E.h\"\n#endif\nint X;\n",
                "#include \"A.h\"\n#include \"N.h\"\n#if WITH_EDITOR\n#include \"E.h\"\n#endif\nint X;\n",
            ),
            (
                "#ifndef A_H\n#define A_H\n#include \"A.h\"\nint X;\n#endif\n",
                "#ifndef A_H\n#define A_H\n#include \"A.h\"\n#include \"N.h\"\nint X;\n#endif\n",
            ),
            (
                "#ifndef A_H\n#define A_H\nint X;\n#endif\n",
                "#ifndef A_H\n#define A_H\n#include \"N.h\"\nint X;\n#endif\n",
            ),
            (
                "// Copyright\r\n\r\nint X;\r\n",
                "// Copyright\r\n\r\n#include \"N.h\"\r\nint X;\r\n",
            ),
            ("#include \"A.h\"", "#include \"A.h\"\n#include \"N.h\""),
            ("", "#include \"N.h\"\n"),
            (
                "#include \"A.h\"\n#include UE_INLINE_GENERATED_CPP_BY_NAME(A)\nint X;\n",
                "#include \"A.h\"\n#include \"N.h\"\n#include UE_INLINE_GENERATED_CPP_BY_NAME(A)\nint X;\n",
            ),
        ] {
            assert_eq!(including(before, "N.h"), after);
        }
    }

    #[test]
    fn reads_names_from_errors() {
        let text = "class UMine : public UBase {};\nUE::Net::FThing Thing;\nOther->Go();\n";
        let document = document(text);
        let error = |line: u32, character: u32, code: &str, message: &str| {
            json!({
                "range": { "start": { "line": line, "character": character } },
                "code": code,
                "message": message,
            })
        };
        let names: Vec<String> = missing_names(
            &document,
            &[
                error(0, 21, "expected_class_name", "Expected class name"),
                error(1, 9, "unknown_typename", "Unknown type name 'FThing'"),
                error(
                    2,
                    5,
                    "incomplete_member_access",
                    "Member access into incomplete type 'UE::UOther'\n\nA.h:1:1: note: 'UNote'",
                ),
                error(2, 0, "typecheck_invalid_operands", "Bad 'UNever'"),
            ],
        )
        .into_iter()
        .map(|name| format!("{}|{}", name.qualifier, name.name))
        .collect();
        assert_eq!(names, ["|UBase", "UE::Net|FThing", "UE|UOther"]);
    }

    fn fixture(root: &Path) -> CodeIndex {
        for (path, contents) in [
            ("Source/Game/Game.Build.cs", ""),
            ("Source/Game/Private/Secret.h", "class USecretWidget {};"),
            ("Source/UMG/UMG.Build.cs", ""),
            (
                "Source/UMG/Public/Blueprint/UserWidget.h",
                "class UMG_API UUserWidget : public UObject { class FInner {}; };",
            ),
            ("Source/UMG/Private/Hidden.h", "class UHiddenWidget {};"),
            (
                "Source/UMG/Public/Forward.h",
                "class UUserWidget; class USecretWidget; class UHiddenWidget;",
            ),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        let mut index = Index::open(vec![root.join("Source")], root.join("index"), "test".into());
        let refreshed = index.start_refresh().run(false, &|_, _| {}).unwrap();
        index.finish_refresh(refreshed).unwrap();
        CodeIndex {
            indexes: vec![index],
        }
    }

    #[test]
    fn offers_headers_that_may_be_included() {
        let directory = tempfile::tempdir().unwrap();
        let index = fixture(directory.path());
        let path = normalize(&directory.path().join("Source/Game/Private/Game.cpp"));
        let includes = |text: &str, name: &str| {
            let document = Document::new(path.as_str().into(), text.into());
            let diagnostics = [json!({
                "code": "unknown_typename",
                "message": format!("Unknown type name '{name}'"),
            })];
            let candidates = candidates(&index, &mut Modules::default(), &document, &diagnostics);
            quick_fixes(
                &document,
                "file:///Game.cpp",
                &candidates,
                &diagnostics,
                |_| None,
            )
            .iter()
            .map(|fix| fix["title"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
        };
        assert_eq!(
            includes("", "UUserWidget"),
            ["Include \"Blueprint/UserWidget.h\""]
        );
        assert_eq!(includes("", "USecretWidget"), ["Include \"Secret.h\""]);
        for (text, name) in [
            ("", "UHiddenWidget"),
            ("", "FInner"),
            ("#include \"Blueprint/UserWidget.h\"\n", "UUserWidget"),
        ] {
            assert!(includes(text, name).is_empty(), "{name}");
        }
    }

    #[test]
    fn offers_the_module_too() {
        let directory = tempfile::tempdir().unwrap();
        let index = fixture(directory.path());
        let path = normalize(&directory.path().join("Source/Game/Private/Game.cpp"));
        let titles = |text: &str, code: &str, message: &str| {
            let document = Document::new(path.as_str().into(), text.into());
            let diagnostics = [json!({ "code": code, "message": message })];
            let candidates = candidates(&index, &mut Modules::default(), &document, &diagnostics);
            let plan = |_: &Candidate| Some("add module UMG to Game.Build.cs".to_string());
            quick_fixes(&document, "", &candidates, &diagnostics, plan)
                .iter()
                .map(|fix| fix["command"]["title"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            titles("", "unknown_typename", "Unknown type name 'UUserWidget'"),
            ["Include \"Blueprint/UserWidget.h\" and add module UMG to Game.Build.cs"]
        );
        let text = "#include \"Blueprint/UserWidget.h\"\n";
        assert_eq!(
            titles(
                text,
                "pp_file_not_found",
                "'Blueprint/UserWidget.h' file not found"
            ),
            ["Add module UMG to Game.Build.cs"]
        );
        let not_found = "'UserWidget.h' file not found";
        assert!(titles(text, "pp_file_not_found", not_found).is_empty());
    }

    #[test]
    fn completes_types_that_are_not_included() {
        let directory = tempfile::tempdir().unwrap();
        let index = fixture(directory.path());
        let path = normalize(&directory.path().join("Source/Game/Private/Game.cpp"));
        let complete = |text: &str| {
            let offset = text.find('|').unwrap();
            let document = Document::new(path.as_str().into(), text.replace('|', "").into_bytes());
            let Some(typed) = typed_name(&document, offset) else {
                return Vec::new();
            };
            let (items, _) = completions(&index, &mut Modules::default(), &document, &typed);
            let mut answer = json!({ "result": { "isIncomplete": false, "items": [
                { "label": " USecretWidget", "filterText": "USecretWidget" },
            ] } });
            add_completions(&mut answer, &typed.prefix, items, false);
            answer["result"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .skip(1)
                .map(|item| item["label"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        for text in ["void F() { UUser| }", "void F() { userw| }"] {
            assert_eq!(complete(text), ["UUserWidget"], "{text}");
        }
        for text in [
            // clangd lists it.
            "void F() { USecr| }",
            "void F() { UHidden| }",
            "void F() { A->UUser| }",
            "void F() { A.UUser| }",
            "void F() { A::UUser| }",
            "// UUser|",
            "#include \"UUser|\"",
            "FString A = \"UUser|\";",
        ] {
            assert!(complete(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn keeps_what_clangd_answers() {
        let mut answer = json!({ "result": null });
        add_quick_fixes(&mut answer, Vec::new());
        assert_eq!(answer, json!({ "result": null }));
        let mut answer = json!({ "result": [
            { "title": "Include \"A.h\" for symbol UA", "kind": "quickfix" },
            { "title": "Extract", "kind": "refactor" },
        ] });
        let fix = |title: &str| json!({ "title": title, "kind": "quickfix" });
        add_quick_fixes(
            &mut answer,
            vec![fix("Include \"A.h\""), fix("Include \"B.h\"")],
        );
        let titles: Vec<&str> = answer["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|action| action["title"].as_str().unwrap())
            .collect();
        assert_eq!(
            titles,
            [
                "Include \"A.h\" for symbol UA",
                "Include \"B.h\"",
                "Extract"
            ]
        );
        let mut answer = json!({ "result": { "isIncomplete": true, "items": [{
            "label": "•min",
            "additionalTextEdits": [{ "newText": "#include <algorithm>\n" }],
        }] } });
        add_completions(&mut answer, "min", Vec::new(), false);
        assert_eq!(
            answer["result"],
            json!({ "isIncomplete": true, "items": [
                { "label": "•min", "additionalTextEdits": [] },
            ] })
        );
    }

    #[test]
    fn includes_the_definition_instead_of_a_forward_declaration() {
        use crate::code_index::{Index, normalize};

        let directory = tempfile::tempdir().unwrap();
        let module = directory.path().join("Game");
        std::fs::create_dir_all(module.join("Public")).unwrap();
        for (name, text) in [
            ("Game.Build.cs", ""),
            ("Public/Mode.h", "class AMode {};"),
            ("Public/Game.h", "class AMode;\nclass AGame {};"),
            ("Public/One.h", "class ATwice {};"),
            ("Public/Two.h", "class ATwice {};"),
        ] {
            std::fs::write(module.join(name), text).unwrap();
        }
        let mut index = Index::open(
            vec![module.clone()],
            directory.path().join("index"),
            "test".into(),
        );
        let refreshed = index.start_refresh().run(false, &|_, _| {}).unwrap();
        index.finish_refresh(refreshed).unwrap();
        index.prepare().unwrap();
        let index = CodeIndex {
            indexes: vec![index],
        };
        let path = normalize(&module.join("Public/User.h"));
        let document = Document::new(path.as_str().into(), "#pragma once\n".into());
        let included = |label: &str, kind: u32| {
            let mut answer = json!({ "result": { "items": [{
                "label": label,
                "kind": kind,
                "additionalTextEdits": [{ "newText": "#include \"Game.h\"\n" }],
            }] } });
            include_definitions(&index, &mut Modules::default(), &document, &mut answer);
            answer["result"]["items"][0]["additionalTextEdits"][0]["newText"]
                .as_str()
                .unwrap()
                .trim()
                .to_string()
        };
        assert_eq!(included("•AMode", 7), "#include \"Mode.h\"");
        // A constructor, another scope's class, and one defined twice.
        assert_eq!(included("•AMode", 4), "#include \"Game.h\"");
        assert_eq!(included("•UE::AMode", 7), "#include \"Game.h\"");
        assert_eq!(included("•ATwice", 7), "#include \"Game.h\"");
    }
}
