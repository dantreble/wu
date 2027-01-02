//! clangd calls what it extracts `placeholder` and `extracted`, and formats the
//! lines around it in LLVM's style when the project has no `.clang-format`.

use super::{Proxy, lock, path_of};
use crate::code_index::resolver::{Document, Resolver};
use crate::lsp::offset_at;
use crate::naming::{self, EXTRACTED_FUNCTION, EXTRACTED_VARIABLE, Suggestion};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

pub struct Tweak {
    uri: String,
    kind: TweakKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TweakKind {
    ExtractVariable,
    ExtractFunction,
    /// "Replace with deduced type"
    ExpandDeducedType,
    Other,
}

impl Tweak {
    /// From wu's request to run a command.
    pub fn requested(message: &Value) -> Option<Self> {
        if message.pointer("/params/command")? != "clangd.applyTweak" {
            return None;
        }
        let argument = message.pointer("/params/arguments/0")?;
        Some(Self {
            uri: argument.get("file")?.as_str()?.to_string(),
            kind: match argument.get("tweakID")?.as_str()? {
                "ExtractVariable" => TweakKind::ExtractVariable,
                "ExtractFunction" => TweakKind::ExtractFunction,
                "ExpandDeducedType" => TweakKind::ExpandDeducedType,
                _ => TweakKind::Other,
            },
        })
    }
}

/// The two places that extracting a variable changes, as byte ranges of the text.
#[derive(Debug, PartialEq, Eq)]
struct Variable {
    /// Where its declaration goes.
    statement: usize,
    /// The type, and anything else before and after the name.
    before_name: String,
    after_name: String,
    expression: std::ops::Range<usize>,
    /// The expression was a statement of its own, and becomes the declaration.
    is_whole_statement: bool,
}

impl Variable {
    fn find(text: &str, edits: &[Value]) -> Option<Self> {
        let mut declaration = None;
        let mut expression = None;
        for edit in edits {
            let range = range_of(text, edit)?;
            let new_text = edit.get("newText")?.as_str()?;
            let old_text = text.get(range.clone())?;
            if new_text.trim().is_empty() && old_text.trim().is_empty() {
                // Formatting of other code.
                continue;
            }
            if let Some(name) = find_word(new_text, EXTRACTED_VARIABLE)
                && new_text.trim() != EXTRACTED_VARIABLE
            {
                let after = &new_text[name + EXTRACTED_VARIABLE.len()..];
                let after = &after[..after.find('=')?];
                if !old_text.trim().is_empty() || declaration.is_some() {
                    return None;
                }
                declaration = Some((
                    range.end,
                    new_text[..name].trim_start().to_string(),
                    after.trim_end().to_string(),
                ));
            } else {
                if expression.is_some() {
                    return None;
                }
                // Formatting can take in the spaces on both sides.
                let start = range.start + old_text.len() - old_text.trim_start().len();
                let trimmed = start..start + old_text.trim().len();
                expression = Some((trimmed, new_text.trim().is_empty()));
            }
        }
        let (statement, before_name, after_name) = declaration?;
        let (expression, is_whole_statement) = expression?;
        (statement <= expression.start).then_some(Self {
            statement,
            before_name,
            after_name,
            expression,
            is_whole_statement,
        })
    }

    fn edits(&self, text: &str, name: &str) -> Vec<Value> {
        let declaration = format!(
            "{}{name}{} = {}",
            self.before_name,
            self.after_name,
            &text[self.expression.clone()]
        );
        if self.is_whole_statement {
            return vec![edit(text, self.expression.clone(), &declaration)];
        }
        let line_start = text[..self.statement].rfind('\n').map_or(0, |end| end + 1);
        let indentation = &text[line_start..self.statement];
        let separator = if indentation.trim().is_empty() {
            let newline = if text[..line_start].ends_with("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            format!("{newline}{indentation}")
        } else {
            " ".to_string()
        };
        let declaration = format!("{declaration};{separator}");
        if self.statement == self.expression.start {
            return vec![edit(
                text,
                self.expression.clone(),
                &format!("{declaration}{name}"),
            )];
        }
        vec![
            edit(text, self.statement..self.statement, &declaration),
            edit(text, self.expression.clone(), name),
        ]
    }
}

impl Proxy {
    /// Gives what clangd extracted an Unreal name, and keeps the formatting of the
    /// code around clangd's edit.
    pub(super) fn correct_tweak(&self, tweak: &Tweak, edit: &mut Value) {
        let Some(changes) = edit.get_mut("changes").and_then(Value::as_object_mut) else {
            return;
        };
        for (uri, edits) in changes {
            let Some(path) = path_of(uri) else {
                continue;
            };
            let open = lock(&self.documents).get(&path).cloned();
            let text = match open {
                Some(text) => text,
                None => match crate::code_index::read_source(Path::new(&path)) {
                    Ok(contents) => Arc::new(String::from_utf8_lossy(&contents).into_owned()),
                    Err(_) => continue,
                },
            };
            let has_format_file = has_format_file(Path::new(&path));
            if !has_format_file && let Some(edits) = edits.as_array_mut() {
                leave_out_formatting(&text, edits);
            }
            match tweak.kind {
                TweakKind::ExtractVariable => {
                    let list = edits.as_array().map_or(&[][..], Vec::as_slice);
                    if let Some(variable) = Variable::find(&text, list) {
                        let name = self.variable_name(tweak, &path, &text, &variable);
                        if has_format_file {
                            replace_name(edits, EXTRACTED_VARIABLE, &name);
                        } else {
                            *edits = json!(variable.edits(&text, &name));
                        }
                        continue;
                    }
                }
                TweakKind::ExtractFunction => {
                    replace_name(edits, EXTRACTED_FUNCTION, "Extracted");
                }
                TweakKind::ExpandDeducedType => {
                    if let Some(edits) = edits.as_array_mut() {
                        self.correct_deduced_type(&tweak.uri, &path, &text, edits, has_format_file);
                    }
                    if has_format_file {
                        continue;
                    }
                    for edit in edits.as_array_mut().into_iter().flatten() {
                        put_pointers_by_type(&text, edit);
                    }
                }
                TweakKind::Other => {}
            }
            if !has_format_file && let Some(edits) = edits.as_array_mut() {
                keep_formatting(&text, edits);
            }
        }
    }

    fn variable_name(&self, tweak: &Tweak, path: &str, text: &str, variable: &Variable) -> String {
        let expression = &text[variable.expression.clone()];
        let mut suggestion = naming::suggest(expression);
        if !suggestion.is_boolean {
            suggestion.is_boolean = variable
                .before_name
                .split_whitespace()
                .any(|word| word == "bool")
                || self.is_boolean(tweak, text, variable, &suggestion);
        }
        let document = Document::new(path.into(), text.as_bytes().to_vec());
        let is_taken = |name: &str| {
            let offset = variable.expression.start;
            self.is_index_ready
                .load(Ordering::Acquire)
                .then(|| {
                    self.with_index(|index| {
                        Resolver::new(index).is_name_taken(&document, offset, name)
                    })
                })
                .flatten()
                .unwrap_or_else(|| find_word(text, name).is_some())
        };
        suggestion.name(is_taken)
    }

    /// Asks clangd for the type of the function or member that gives the value.
    fn is_boolean(
        &self,
        tweak: &Tweak,
        text: &str,
        variable: &Variable,
        suggestion: &Suggestion,
    ) -> bool {
        let Some(offset) = suggestion.type_from else {
            return false;
        };
        let answer = self.ask_clangd(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": tweak.uri },
                "position": position_at(text, variable.expression.start + offset),
            }),
        );
        answer
            .as_ref()
            .and_then(|answer| answer.pointer("/result/contents/value")?.as_str())
            .is_some_and(|hover| {
                hover.lines().any(|line| {
                    // `→ bool` or `Type: const bool &`, with backticks in Markdown.
                    line.strip_prefix("→ ")
                        .or_else(|| line.strip_prefix("Type: "))
                        .map(|type_name| type_name.replace(['`', '&'], ""))
                        .is_some_and(|type_name| {
                            type_name.trim().trim_start_matches("const ") == "bool"
                        })
                })
            })
    }
}

/// Whether clangd formats the file at `path` the way the project wants.
fn has_format_file(path: &Path) -> bool {
    path.ancestors().skip(1).any(|folder| {
        folder.join(".clang-format").is_file() || folder.join("_clang-format").is_file()
    })
}

/// Writes `AActor* Owner`, as Unreal does, for clangd's `AActor *Owner`.
fn put_pointers_by_type(text: &str, edit: &mut Value) {
    let range = range_of(text, edit);
    let old = range.clone().and_then(|range| text.get(range));
    let new = edit.get("newText").and_then(Value::as_str);
    let (Some(range), Some(old), Some(new)) = (range, old, new) else {
        return;
    };
    if new.trim().is_empty() {
        return;
    }
    let mut type_name = new.replace(" *", "*").replace(" &", "&");
    if text[range.end..].starts_with(['*', '&']) {
        // `auto*`
        type_name.truncate(type_name.trim_end().len());
    } else if type_name.trim_end() == type_name {
        type_name.push_str(&old[old.trim_end().len()..]);
    }
    edit["newText"] = json!(type_name);
}

/// Drops the edits that only apply LLVM's style to other code. It also wraps long
/// comments, strings and macros, which adds and removes `//`, `"` and `\`.
fn leave_out_formatting(text: &str, edits: &mut Vec<Value>) {
    let is_formatting = |code: &str| {
        code.chars()
            .all(|character| character.is_whitespace() || "/*\"\\".contains(character))
    };
    edits.retain(|edit| {
        let old = range_of(text, edit).and_then(|range| text.get(range));
        let new = edit.get("newText").and_then(Value::as_str);
        !(old.is_some_and(is_formatting) && new.is_some_and(is_formatting))
    });
}

/// Keeps the spaces around the code that clangd's edits change, and indents new
/// lines like that code.
fn keep_formatting(text: &str, edits: &mut [Value]) {
    for edit in edits {
        let old = range_of(text, edit).and_then(|range| text.get(range));
        let new = edit.get("newText").and_then(Value::as_str);
        if let (Some(old), Some(new)) = (old, new) {
            edit["newText"] = json!(with_formatting_of(old, new, text.contains("\n\t")));
        }
    }
}

fn with_formatting_of(old: &str, new: &str, uses_tabs: bool) -> String {
    let core = new.trim();
    let (new_start, new_end) = new.split_at(new.len() - new.trim_start().len());
    let new_end = &new_end[core.len()..];
    // All of `old` can be the space before a new statement.
    let old_start = &old[..old.len() - old.trim_start().len()];
    let old_end = &old[old.trim_end().len()..];
    let choose = |old: &str, new: &str| {
        if old.is_empty() || new.is_empty() {
            new
        } else {
            old
        }
        .to_string()
    };
    let old_end = if old_end.is_empty() && old.trim().is_empty() {
        old
    } else {
        old_end
    };
    let start = choose(old_start, new_start);
    let end = choose(old_end, new_end);

    // How deep the code here is, in clangd's spaces and as it was.
    let indentation = |space: &str| space.rsplit_once('\n').map(|(_, line)| line.to_string());
    let (clangd_indentation, own_indentation) = [(new_start, old_start), (new_end, old_end)]
        .into_iter()
        .find_map(|(new, old)| Some((indentation(new)?.len(), indentation(old)?)))
        .unwrap_or_default();
    let mut lines = core.split('\n');
    let mut code = lines.next().unwrap_or("").to_string();
    for line in lines {
        code.push('\n');
        let content = line.trim_start_matches(' ');
        let depth = (line.len() - content.len()).checked_sub(clangd_indentation);
        match depth {
            // The lines of a raw string are part of its value.
            _ if core.contains("R\"") => code.push_str(line),
            Some(depth) if uses_tabs && !content.trim().is_empty() => {
                code.push_str(&own_indentation);
                code.push_str(&"\t".repeat(depth.div_ceil(2)));
                code.push_str(content);
            }
            _ => code.push_str(line),
        }
    }
    format!("{start}{code}{end}")
}

fn replace_name(edits: &mut Value, old: &str, new: &str) {
    for edit in edits.as_array_mut().into_iter().flatten() {
        // The first is the declaration's. Later ones are in the extracted code.
        if let Some(text) = edit.get("newText").and_then(Value::as_str)
            && let Some(start) = find_word(text, old)
        {
            edit["newText"] = json!(format!(
                "{}{new}{}",
                &text[..start],
                &text[start + old.len()..]
            ));
        }
    }
}

fn find_word(text: &str, word: &str) -> Option<usize> {
    let is_name = |character: char| character.is_alphanumeric() || character == '_';
    text.match_indices(word)
        .map(|(start, _)| start)
        .find(|start| {
            !text[..*start].ends_with(is_name) && !text[start + word.len()..].starts_with(is_name)
        })
}

pub(super) fn range_of(text: &str, edit: &Value) -> Option<std::ops::Range<usize>> {
    let offset = |end: &str| {
        let line = edit.pointer(&format!("/range/{end}/line"))?.as_u64()?;
        let character = edit.pointer(&format!("/range/{end}/character"))?.as_u64()?;
        offset_at(text, line as usize, character as usize)
    };
    let range = offset("start")?..offset("end")?;
    (range.start <= range.end).then_some(range)
}

pub(super) fn position_at(text: &str, offset: usize) -> Value {
    let before = &text[..offset];
    let line_start = before.rfind('\n').map_or(0, |end| end + 1);
    json!({
        "line": before.matches('\n').count(),
        "character": before[line_start..].encode_utf16().count(),
    })
}

pub(super) fn edit(text: &str, range: std::ops::Range<usize>, new_text: &str) -> Value {
    json!({
        "range": {
            "start": position_at(text, range.start),
            "end": position_at(text, range.end),
        },
        "newText": new_text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clangd_proxy::apply_change;

    /// Applies clangd's `edits`, given as the text to replace and the new text,
    /// with the variable called `Name`.
    fn extracted(text: &str, edits: &[(&str, &str)]) -> Option<String> {
        let edits: Vec<Value> = edits
            .iter()
            .map(|(old, new)| {
                let start = text.find(old).unwrap();
                edit(text, start..start + old.len(), new)
            })
            .collect();
        let mut result = text.to_string();
        for edit in Variable::find(text, &edits)?
            .edits(text, "Name")
            .iter()
            .rev()
        {
            let change = json!({ "range": edit["range"], "text": edit["newText"] });
            apply_change(&mut result, &change);
        }
        Some(result)
    }

    #[test]
    fn keeps_the_formatting_around_a_variable() {
        // clangd wraps at 80 columns, and turns the tabs on both sides into spaces.
        assert_eq!(
            extracted(
                "{\r\n\tA();\r\n\tB(Long *  C);\r\n\tD();\r\n}",
                &[
                    (
                        "\r\n\tB",
                        "\n        float placeholder =\n            Long * C;\n        B"
                    ),
                    ("Long *  C", "placeholder"),
                    ("\r\n\tD", "\n        D"),
                ]
            ),
            None,
            "edits never include code that stays"
        );
        assert_eq!(
            extracted(
                "{\r\n\tB(Long *  C);\r\n\t\tD();\r\n}",
                &[
                    (
                        "\r\n\t",
                        "\n        float placeholder =\n            Long * C;\n        "
                    ),
                    ("Long *  C", "placeholder"),
                    ("\r\n\t\t", "\n        "),
                ]
            )
            .as_deref(),
            Some("{\r\n\tfloat Name = Long *  C;\r\n\tB(Name);\r\n\t\tD();\r\n}")
        );
    }

    #[test]
    fn handles_statements_that_start_with_the_expression() {
        assert_eq!(
            extracted(
                "{\n\tA()->B();\n}",
                &[
                    ("\n\t", "\n  auto placeholder = A();\n  "),
                    ("A()", "placeholder")
                ]
            )
            .as_deref(),
            Some("{\n\tauto Name = A();\n\tName->B();\n}")
        );
        assert_eq!(
            extracted(
                "{\n\tA();\n}",
                &[("\n\t", "\n  auto placeholder = A()"), ("A()", "")]
            )
            .as_deref(),
            Some("{\n\tauto Name = A();\n}")
        );
        assert_eq!(
            extracted(
                "if (C) { B(A()); }",
                &[
                    ("{ ", "{\n  auto placeholder = A();\n  "),
                    ("A()", "placeholder")
                ]
            ),
            None
        );
        assert_eq!(
            extracted(
                "if (C) {  B(A()); }",
                &[
                    ("  ", "\n  int (*placeholder)(int) = A();\n  "),
                    ("A()", "placeholder")
                ]
            )
            .as_deref(),
            Some("if (C) {  int (*Name)(int) = A(); B(Name); }")
        );
    }

    #[test]
    fn keeps_spaces_around_the_expression() {
        assert_eq!(
            extracted(
                "{\n\tif (A &&  B[1].C) {}\n}",
                &[
                    ("\n\t", "\n  auto placeholder = B[1];\n  "),
                    ("  B[1]", " placeholder")
                ]
            )
            .as_deref(),
            Some("{\n\tauto Name = B[1];\n\tif (A &&  Name.C) {}\n}")
        );
    }

    #[test]
    fn keeps_the_formatting_around_other_edits() {
        let text = "{\n\tauto  A = B();\n\n\tswitch (A)\n\t{\n\t}\n}";
        let replace = |old: &str, new: &str| {
            let start = text.find(old).unwrap();
            edit(text, start..start + old.len(), new)
        };
        let mut edits = vec![
            replace("\n\t", "\n        "),
            replace("auto", "float"),
            replace(" B", "\n            B"),
            replace("\n\n\t", "\n\n        "),
        ];
        edits[2] = replace(" B", "\n            C");
        leave_out_formatting(text, &mut edits);
        keep_formatting(text, &mut edits);
        let new_texts: Vec<_> = edits.iter().map(|edit| &edit["newText"]).collect();
        assert_eq!(new_texts, ["float", " C"]);

        assert_eq!(
            with_formatting_of(
                "\n\t",
                "\n        case A:\n          break;\n        ",
                true
            ),
            "\n\tcase A:\n\t\tbreak;\n\t"
        );
        assert_eq!(
            with_formatting_of("", "void A() {\n  B(C,\n    D);\n}\n", true),
            "void A() {\n\tB(C,\n\t\tD);\n}\n"
        );
        let raw = "R\"(a\n  b)\"";
        assert_eq!(with_formatting_of("\"a\"", raw, true), raw);
    }

    #[test]
    fn leaves_comments_as_they_are() {
        // clangd wraps what is longer than 80 columns.
        let text = "{\n\tauto A = B(\"C D\");\n\t// E F\n\t// G\n\t/* H I */\n}";
        let replace = |old: &str, offset: usize, length: usize, new: &str| {
            let start = text.find(old).unwrap() + offset;
            edit(text, start..start + length, new)
        };
        let mut edits = vec![
            replace("auto", 0, 4, "float"),
            replace("C D", 1, 1, " \"\n          \""),
            replace("E F", 1, 1, "\n        // "),
            replace("\n\t// G", 0, 5, " "),
            replace("H I", 1, 1, "\n         * "),
        ];
        leave_out_formatting(text, &mut edits);
        assert_eq!(edits, [replace("auto", 0, 4, "float")]);
    }

    #[test]
    fn puts_pointers_by_the_type() {
        let text = "auto Owner; auto& Item; auto* Door;";
        for (old, new, expected) in [
            ("auto ", "AActor *", "AActor* "),
            ("auto&", "AActor *&", "AActor*&"),
            ("auto", "TArray<AActor *>", "TArray<AActor*>"),
        ] {
            let start = text.find(old).unwrap();
            let mut edit = edit(text, start..start + old.len(), new);
            put_pointers_by_type(text, &mut edit);
            assert_eq!(edit["newText"], expected);
        }
        let start = text.find("auto*").unwrap();
        let mut edit = edit(text, start..start + 4, "AActor ");
        put_pointers_by_type(text, &mut edit);
        assert_eq!(edit["newText"], "AActor");
    }

    #[test]
    fn replaces_whole_names_only() {
        let mut edits = json!([
            { "newText": "void AFoo::extracted(int extracted_) {}" },
            { "newText": "\n  extracted(1);" },
            { "newText": "unextracted" },
        ]);
        replace_name(&mut edits, EXTRACTED_FUNCTION, "Extracted");
        assert_eq!(
            edits[0]["newText"],
            "void AFoo::Extracted(int extracted_) {}"
        );
        assert_eq!(edits[1]["newText"], "\n  Extracted(1);");
        assert_eq!(edits[2]["newText"], "unextracted");
    }
}
