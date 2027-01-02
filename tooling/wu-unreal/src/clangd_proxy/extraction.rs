//! clangd calls what it extracts `placeholder` and `extracted`, and formats the
//! lines around it in LLVM's style when the project has no `.clang-format`.

use super::{Proxy, lock, path_of};
use crate::code_index::resolver::{Document, Resolver};
use crate::lsp::offset_at;
use crate::naming::{self, EXTRACTED_FUNCTION, EXTRACTED_VARIABLE, Suggestion};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::Ordering;

pub struct Extraction {
    uri: String,
    is_function: bool,
}

impl Extraction {
    /// From wu's request to run a command.
    pub fn requested(message: &Value) -> Option<Self> {
        if message.pointer("/params/command")? != "clangd.applyTweak" {
            return None;
        }
        let argument = message.pointer("/params/arguments/0")?;
        let is_function = match argument.get("tweakID")?.as_str()? {
            "ExtractVariable" => false,
            "ExtractFunction" => true,
            _ => return None,
        };
        Some(Self {
            uri: argument.get("file")?.as_str()?.to_string(),
            is_function,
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
    /// Gives clangd's edit an Unreal name. Leaves an edit that it does not
    /// understand as it is.
    pub(super) fn name_extracted(&self, extraction: &Extraction, edit: &mut Value) {
        let Some(path) = path_of(&extraction.uri) else {
            return;
        };
        let Some(text) = lock(&self.documents).get(&path).cloned() else {
            return;
        };
        let Some(changes) = edit.get_mut("changes").and_then(Value::as_object_mut) else {
            return;
        };
        if extraction.is_function {
            for edits in changes.values_mut() {
                replace_name(edits, EXTRACTED_FUNCTION, "Extracted");
            }
            return;
        }
        let Some(edits) = changes
            .iter_mut()
            .find(|(uri, _)| path_of(uri).as_ref() == Some(&path))
            .map(|(_, edits)| edits)
        else {
            return;
        };
        let Some(variable) = Variable::find(&text, edits.as_array().map_or(&[], Vec::as_slice))
        else {
            return;
        };
        let expression = &text[variable.expression.clone()];
        let mut suggestion = naming::suggest(expression);
        if !suggestion.is_boolean {
            suggestion.is_boolean = variable
                .before_name
                .split_whitespace()
                .any(|word| word == "bool")
                || self.is_boolean(extraction, &text, &variable, &suggestion);
        }
        let document = Document::new(path.as_str().into(), text.as_bytes().to_vec());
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
                .unwrap_or_else(|| find_word(&text, name).is_some())
        };
        let name = suggestion.name(is_taken);
        if has_format_file(Path::new(&path)) {
            replace_name(edits, EXTRACTED_VARIABLE, &name);
        } else {
            *edits = json!(variable.edits(&text, &name));
        }
    }

    /// Asks clangd for the type of the function or member that gives the value.
    fn is_boolean(
        &self,
        extraction: &Extraction,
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
                "textDocument": { "uri": extraction.uri },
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

fn range_of(text: &str, edit: &Value) -> Option<std::ops::Range<usize>> {
    let offset = |end: &str| {
        let line = edit.pointer(&format!("/range/{end}/line"))?.as_u64()?;
        let character = edit.pointer(&format!("/range/{end}/character"))?.as_u64()?;
        offset_at(text, line as usize, character as usize)
    };
    let range = offset("start")?..offset("end")?;
    (range.start <= range.end).then_some(range)
}

fn position_at(text: &str, offset: usize) -> Value {
    let before = &text[..offset];
    let line_start = before.rfind('\n').map_or(0, |end| end + 1);
    json!({
        "line": before.matches('\n').count(),
        "character": before[line_start..].encode_utf16().count(),
    })
}

fn edit(text: &str, range: std::ops::Range<usize>, new_text: &str) -> Value {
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
