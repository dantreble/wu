//! Edits to `*.Build.cs` files and to `.uproject`/`.uplugin` descriptors that
//! keep the rest of the file as it was written. Text in, text out.

use crate::code_index::scanner::{Lexer, Token, TokenKind, matching_bracket};

/// Which of a module's dependency lists a module goes into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dependency {
    /// Code that uses this module's headers needs it too.
    Public,
    Private,
    /// Private, and only when building the editor: other builds do not have it.
    EditorOnly,
}

const PUBLIC_LIST: &str = "PublicDependencyModuleNames";
const PRIVATE_LIST: &str = "PrivateDependencyModuleNames";

struct Source<'a> {
    text: &'a str,
    /// C# and JSON share comments, strings and brackets with C++.
    tokens: Vec<Token>,
}

/// An `X.Add(…)` or `X.AddRange(…)` on a dependency list.
struct Statement {
    is_public: bool,
    /// Runs whenever the constructor does, rather than under an `if`.
    is_unconditional: bool,
    first: usize,
    /// The closing parenthesis.
    last: usize,
}

struct Constructor {
    open: usize,
    close: usize,
    /// What it calls its `ReadOnlyTargetRules`.
    target: String,
}

impl<'a> Source<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            tokens: Lexer::new(text.as_bytes()).collect(),
        }
    }

    fn token_text(&self, index: usize) -> &'a str {
        self.tokens
            .get(index)
            .and_then(|token| self.text.get(token.start..token.end))
            .unwrap_or("")
    }

    fn is(&self, index: usize, byte: u8) -> bool {
        self.tokens.get(index).is_some_and(|token| token.is(byte))
    }

    /// The contents of the string literal at `index`.
    fn string(&self, index: usize) -> Option<&'a str> {
        let token = self.tokens.get(index)?;
        if token.kind != TokenKind::String {
            return None;
        }
        self.token_text(index).strip_prefix('"')?.strip_suffix('"')
    }

    fn line_ending(&self) -> &'static str {
        if self.text.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        }
    }

    /// The whitespace that starts the line of the token at `index`.
    fn indentation(&self, index: usize) -> &'a str {
        let start = self.tokens.get(index).map_or(0, |token| token.start);
        let line = self.text[..start].rfind('\n').map_or(0, |end| end + 1);
        let line = &self.text[line..];
        let end = line
            .find(|character| character != ' ' && character != '\t')
            .unwrap_or(line.len());
        &line[..end]
    }

    /// One more level of indentation, in the kind of whitespace the file uses.
    fn indentation_unit(indentation: &str) -> &'static str {
        if indentation.starts_with(' ') {
            "    "
        } else {
            "\t"
        }
    }

    fn is_first_on_line(&self, index: usize) -> bool {
        index == 0 || self.tokens[index - 1].line != self.tokens[index].line
    }

    /// Where the line holding `offset` ends, before its line ending.
    fn line_end(&self, offset: usize) -> usize {
        let end = self.text[offset..]
            .find('\n')
            .map_or(self.text.len(), |length| offset + length);
        if self.text[offset..end].ends_with('\r') {
            end - 1
        } else {
            end
        }
    }

    fn replace(&self, range: std::ops::Range<usize>, new: &str) -> String {
        let mut text = self.text.to_string();
        text.replace_range(range, new);
        text
    }

    fn constructor(&self, class: &str) -> Option<Constructor> {
        (1..self.tokens.len()).find_map(|index| {
            let is_constructor = self.token_text(index).eq_ignore_ascii_case(class)
                && self.is(index + 1, b'(')
                && self.token_text(index - 1) == "public";
            if !is_constructor {
                return None;
            }
            let close_parameters = matching_bracket(&self.tokens, index + 1);
            let open = (close_parameters..self.tokens.len()).find(|index| self.is(*index, b'{'))?;
            let close = matching_bracket(&self.tokens, open);
            self.is(close, b'}').then(|| Constructor {
                open,
                close,
                target: self.token_text(close_parameters - 1).to_string(),
            })
        })
    }

    fn statements(&self, constructor: Option<&Constructor>) -> Vec<Statement> {
        let mut statements = Vec::new();
        let mut directive_depth = 0;
        for index in 0..self.tokens.len() {
            let name = self.token_text(index);
            match name {
                "if" if index > 0 && self.is(index - 1, b'#') => directive_depth += 1,
                "endif" if index > 0 && self.is(index - 1, b'#') => directive_depth -= 1,
                _ => {}
            }
            let is_list = name == PUBLIC_LIST || name == PRIVATE_LIST;
            let is_added_to = self.is(index + 1, b'.')
                && matches!(self.token_text(index + 2), "Add" | "AddRange")
                && self.is(index + 3, b'(');
            if !is_list || !is_added_to {
                continue;
            }
            let last = matching_bracket(&self.tokens, index + 3);
            if !self.is(last, b')') {
                continue;
            }
            let depth_in_constructor = constructor
                .filter(|constructor| constructor.open < index && index < constructor.close)
                .map(|constructor| {
                    let bodies = |byte| {
                        (constructor.open..index)
                            .filter(|index| self.is(*index, byte))
                            .count()
                    };
                    bodies(b'{') - bodies(b'}')
                });
            let follows_statement = index > 0
                && [b';', b'{', b'}']
                    .iter()
                    .any(|byte| self.is(index - 1, *byte));
            statements.push(Statement {
                is_public: name == PUBLIC_LIST,
                is_unconditional: depth_in_constructor == Some(1)
                    && follows_statement
                    && directive_depth == 0,
                first: index,
                last,
            });
        }
        statements
    }
}

/// The modules a `*.Build.cs` names in its dependency lists, under any condition.
pub fn dependencies(text: &str) -> Vec<String> {
    let source = Source::new(text);
    source
        .statements(None)
        .iter()
        .flat_map(|statement| statement.first..statement.last)
        .filter_map(|index| source.string(index).map(str::to_string))
        .collect()
}

/// `text`, the `*.Build.cs` of the module `owner`, with a dependency on
/// `module` added. `None` when there is no constructor to add it to.
pub fn add_dependency(
    text: &str,
    owner: &str,
    module: &str,
    dependency: Dependency,
) -> Option<String> {
    let source = Source::new(text);
    let constructor = source.constructor(owner)?;
    let statements = source.statements(Some(&constructor));
    let usable: Vec<&Statement> = statements
        .iter()
        .filter(|statement| statement.is_unconditional)
        .collect();
    let line_ending = source.line_ending();

    if dependency != Dependency::EditorOnly {
        let is_public = dependency == Dependency::Public;
        let added = usable
            .iter()
            .filter(|statement| statement.is_public == is_public)
            .find_map(|statement| add_to_list(&source, statement, module));
        if added.is_some() {
            return added;
        }
    }

    let list = if dependency == Dependency::Public {
        PUBLIC_LIST
    } else {
        PRIVATE_LIST
    };
    // After the last statement of its kind, or at the end of the constructor.
    let (offset, indentation) = match usable.last() {
        Some(statement) => {
            let end = if source.is(statement.last + 1, b';') {
                statement.last + 1
            } else {
                statement.last
            };
            (
                source.line_end(source.tokens[end].end),
                source.indentation(statement.first).to_string(),
            )
        }
        None => (source.tokens[constructor.open].end, {
            let outer = source.indentation(constructor.close);
            format!("{outer}{}", Source::indentation_unit(outer))
        }),
    };
    let statement = format!("{list}.Add(\"{module}\");");
    let added = if dependency == Dependency::EditorOnly {
        [
            String::new(),
            format!("if ({}.bBuildEditor)", constructor.target),
            "{".into(),
            format!("{}{statement}", Source::indentation_unit(&indentation)),
            "}".into(),
        ]
        .map(|line| {
            if line.is_empty() {
                line_ending.to_string()
            } else {
                format!("{line_ending}{indentation}{line}")
            }
        })
        .concat()
    } else {
        format!("{line_ending}{indentation}{statement}")
    };
    Some(source.replace(offset..offset, &added))
}

/// Adds to the `{ … }` or `[ … ]` of an `AddRange`, in the style it has.
fn add_to_list(source: &Source, statement: &Statement, module: &str) -> Option<String> {
    let mut range = statement.first..statement.last;
    let open = range
        .clone()
        .skip(4)
        .find(|index| source.is(*index, b'{') || source.is(*index, b'['))
        // Past the `[]` of `new string[] { … }`.
        .map(|index| {
            if source.is(index, b'[') && source.is(index + 1, b']') && source.is(index + 2, b'{') {
                index + 2
            } else {
                index
            }
        })?;
    let close = matching_bracket(&source.tokens, open);
    if close >= statement.last || range.any(|index| source.is(index, b'#')) {
        return None;
    }
    let is_closed_on = |index: usize| source.tokens[index].line == source.tokens[close].line;
    let line_ending = source.line_ending();
    if open + 1 == close {
        let start = source.tokens[open].end;
        return Some(if is_closed_on(open) {
            source.replace(
                start..source.tokens[close].start,
                &format!(" \"{module}\" "),
            )
        } else {
            let indentation = source.indentation(close);
            source.replace(
                start..start,
                &format!(
                    "{line_ending}{indentation}{}\"{module}\"",
                    Source::indentation_unit(indentation)
                ),
            )
        });
    }
    let has_trailing_comma = source.is(close - 1, b',');
    let last = if has_trailing_comma {
        close.checked_sub(2)?
    } else {
        close - 1
    };
    let end = source.tokens[last].end;
    if is_closed_on(last) {
        let end = if has_trailing_comma {
            source.tokens[close - 1].end
        } else {
            end
        };
        let added = if has_trailing_comma {
            format!(" \"{module}\",")
        } else {
            format!(", \"{module}\"")
        };
        return Some(source.replace(end..end, &added));
    }
    // On a new line, after any comment on the last element's line.
    let line_end = source.line_end(source.tokens[close - 1].end);
    let rest = &source.text[end..line_end];
    let comma = if has_trailing_comma { "" } else { "," };
    let trailing = if has_trailing_comma { "," } else { "" };
    let indentation = source.indentation(last);
    Some(source.replace(
        end..line_end,
        &format!("{comma}{rest}{line_ending}{indentation}\"{module}\"{trailing}"),
    ))
}

/// `text`, a `.uproject` or `.uplugin`, with `plugin` enabled. `None` when it
/// already is, or when the descriptor cannot be read.
pub fn enable_plugin(text: &str, plugin: &str) -> Option<String> {
    let source = Source::new(text);
    let root = (0..source.tokens.len()).find(|index| source.is(*index, b'{'))?;
    let end = matching_bracket(&source.tokens, root);
    if !source.is(end, b'}') {
        return None;
    }
    let line_ending = source.line_ending();
    let unit = if source.is_first_on_line(root + 1) && root + 1 < end {
        source.indentation(root + 1)
    } else {
        "\t"
    };
    let entry = |indentation: &str| {
        [
            "{".to_string(),
            format!("{unit}\"Name\": \"{plugin}\","),
            format!("{unit}\"Enabled\": true"),
            "}".to_string(),
        ]
        .map(|line| format!("{line_ending}{indentation}{line}"))
        .concat()
    };

    let Some(list) = value_of(&source, root, "Plugins") else {
        let start = source.tokens[end - 1].end;
        let comma = if end - 1 == root || source.is(end - 1, b',') {
            ""
        } else {
            ","
        };
        let added = format!(
            "{comma}{line_ending}{unit}\"Plugins\": [{}{line_ending}{unit}]",
            entry(&unit.repeat(2))
        );
        return Some(source.replace(start..start, &added));
    };
    if !source.is(list, b'[') {
        return None;
    }
    let list_end = matching_bracket(&source.tokens, list);
    let mut index = list + 1;
    let mut last_entry = None;
    while index < list_end {
        if source.is(index, b'{') {
            let is_named = value_of(&source, index, "Name")
                .and_then(|value| source.string(value))
                .is_some_and(|name| name.eq_ignore_ascii_case(plugin));
            if is_named {
                let enabled = value_of(&source, index, "Enabled")?;
                let token = source.tokens[enabled];
                return (source.token_text(enabled) == "false")
                    .then(|| source.replace(token.start..token.end, "true"));
            }
            last_entry = Some(index);
            index = matching_bracket(&source.tokens, index);
        }
        index += 1;
    }
    Some(match last_entry {
        Some(last) => {
            let end = source.tokens[matching_bracket(&source.tokens, last)].end;
            source.replace(end..end, &format!(",{}", entry(source.indentation(last))))
        }
        None => {
            let indentation = source.indentation(list);
            source.replace(
                source.tokens[list].end..source.tokens[list_end].start,
                &format!(
                    "{}{line_ending}{indentation}",
                    entry(&format!("{indentation}{unit}"))
                ),
            )
        }
    })
}

/// The value of `key` in the JSON object that opens at `object`.
fn value_of(source: &Source, object: usize, key: &str) -> Option<usize> {
    let end = matching_bracket(&source.tokens, object);
    let mut index = object + 1;
    while index < end {
        if source.is(index, b'{') || source.is(index, b'[') {
            index = matching_bracket(&source.tokens, index);
        } else if source.is(index + 1, b':')
            && source
                .string(index)
                .is_some_and(|name| name.eq_ignore_ascii_case(key))
        {
            return Some(index + 2);
        }
        index += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Build.cs with these lines in its constructor.
    fn rules(body: &str) -> String {
        format!(
            "using UnrealBuildTool;\n\npublic class Game : ModuleRules\n{{\n\tpublic Game(ReadOnlyTargetRules Target) : base(Target)\n\t{{\n{body}\t}}\n}}\n"
        )
    }

    fn check(before: &str, dependency: Dependency, after: &str) {
        let added = add_dependency(&rules(before), "Game", "UMG", dependency);
        assert_eq!(added.as_deref(), Some(rules(after).as_str()));
        assert!(dependencies(&added.unwrap()).contains(&"UMG".to_string()));
        // Windows line endings stay as they are.
        let windows = |text: &str| rules(text).replace('\n', "\r\n");
        assert_eq!(
            add_dependency(&windows(before), "Game", "UMG", dependency),
            Some(windows(after))
        );
    }

    #[test]
    fn adds_to_the_list_in_its_style() {
        use Dependency::*;
        // Unreal's own template.
        let template = "\t\tPublicDependencyModuleNames.AddRange(new string[] { \"Core\", \"Engine\" });\n\n\t\tPrivateDependencyModuleNames.AddRange(new string[] {  });\n\n\t\t// PrivateDependencyModuleNames.AddRange(new string[] { \"Slate\" });\n";
        check(
            template,
            Public,
            &template.replace("\"Engine\" }", "\"Engine\", \"UMG\" }"),
        );
        check(template, Private, &template.replace("{  }", "{ \"UMG\" }"));
        check(
            "\t\tPublicDependencyModuleNames.AddRange(\n\t\t\tnew string[]\n\t\t\t{\n\t\t\t\t\"Core\",\n\t\t\t\t\"Engine\" // for actors\n\t\t\t\t// \"Slate\",\n\t\t\t}\n\t\t\t);\n",
            Public,
            "\t\tPublicDependencyModuleNames.AddRange(\n\t\t\tnew string[]\n\t\t\t{\n\t\t\t\t\"Core\",\n\t\t\t\t\"Engine\", // for actors\n\t\t\t\t\"UMG\"\n\t\t\t\t// \"Slate\",\n\t\t\t}\n\t\t\t);\n",
        );
        check(
            "\t\tPrivateDependencyModuleNames.AddRange(new[]\n\t\t{\n\t\t\t\"Core\",\n\t\t});\n",
            Private,
            "\t\tPrivateDependencyModuleNames.AddRange(new[]\n\t\t{\n\t\t\t\"Core\",\n\t\t\t\"UMG\",\n\t\t});\n",
        );
        check(
            "\t\tPublicDependencyModuleNames.AddRange([\"Core\"]);\n",
            Public,
            "\t\tPublicDependencyModuleNames.AddRange([\"Core\", \"UMG\"]);\n",
        );
        check(
            "\t\tPublicDependencyModuleNames.AddRange(new string[] {\n\t\t});\n",
            Public,
            "\t\tPublicDependencyModuleNames.AddRange(new string[] {\n\t\t\t\"UMG\"\n\t\t});\n",
        );
    }

    #[test]
    fn adds_a_statement_when_no_list_fits() {
        use Dependency::*;
        check(
            "\t\tPublicDependencyModuleNames.Add(\"Core\");\n\t\tbUseUnity = false;\n",
            Private,
            "\t\tPublicDependencyModuleNames.Add(\"Core\");\n\t\tPrivateDependencyModuleNames.Add(\"UMG\");\n\t\tbUseUnity = false;\n",
        );
        // Lists under a condition are not for every build.
        let conditional = "\t\tif (Target.bBuildEditor)\n\t\t{\n\t\t\tPrivateDependencyModuleNames.AddRange(new string[] { \"UnrealEd\" });\n\t\t}\n\t\tif (Target.bBuildEditor) PrivateDependencyModuleNames.AddRange(new string[] { \"Kismet\" });\n";
        check(
            conditional,
            Private,
            &format!("\t\tPrivateDependencyModuleNames.Add(\"UMG\");\n{conditional}"),
        );
        check(
            "\t\tPublicDependencyModuleNames.AddRange(new string[] { \"Core\" });\n",
            EditorOnly,
            "\t\tPublicDependencyModuleNames.AddRange(new string[] { \"Core\" });\n\n\t\tif (Target.bBuildEditor)\n\t\t{\n\t\t\tPrivateDependencyModuleNames.Add(\"UMG\");\n\t\t}\n",
        );
        assert_eq!(add_dependency("class X {}", "Game", "UMG", Public), None);
    }

    #[test]
    fn keeps_indenting_with_spaces() {
        let text = rules("\t\tPublicDependencyModuleNames.Add(\"Core\");\n").replace('\t', "    ");
        let added = add_dependency(&text, "Game", "UMG", Dependency::EditorOnly).unwrap();
        assert!(added.contains("\n            PrivateDependencyModuleNames.Add(\"UMG\");\n"));
        assert!(!added.contains('\t'));
    }

    #[test]
    fn reads_dependencies() {
        let text = rules(
            "\t\tPublicDependencyModuleNames.AddRange(new string[] { \"Core\", /* \"No\" */ \"Engine\" });\n\t\tif (X) { PrivateDependencyModuleNames.Add(\"UnrealEd\"); }\n\t\tDynamicallyLoadedModuleNames.Add(\"Late\");\n",
        );
        assert_eq!(dependencies(&text), ["Core", "Engine", "UnrealEd"]);
    }

    #[test]
    fn enables_plugins() {
        let entry = |name: &str, enabled: bool| {
            format!("\t\t{{\n\t\t\t\"Name\": \"{name}\",\n\t\t\t\"Enabled\": {enabled}\n\t\t}}")
        };
        let project = |plugins: &str| {
            format!(
                "{{\n\t\"FileVersion\": 3,\n\t\"Modules\": [\n\t\t{{ \"Name\": \"Niagara\" }}\n\t],\n\t\"Plugins\": [\n{plugins}\n\t]\n}}\n"
            )
        };
        let one = project(&entry("Paper2D", true));
        let both = project(&format!(
            "{},\n{}",
            entry("Paper2D", true),
            entry("Niagara", true)
        ));
        assert_eq!(enable_plugin(&one, "Niagara").as_ref(), Some(&both));
        assert_eq!(enable_plugin(&both, "Niagara"), None);
        assert_eq!(
            enable_plugin(&project(&entry("Niagara", false)), "Niagara"),
            Some(project(&entry("Niagara", true)))
        );
        let without = "{\n\t\"FileVersion\": 3,\n\t\"Category\": \"\"\n}\n";
        let with = enable_plugin(without, "Niagara").unwrap();
        assert_eq!(
            with,
            format!(
                "{{\n\t\"FileVersion\": 3,\n\t\"Category\": \"\",\n\t\"Plugins\": [\n{}\n\t]\n}}\n",
                entry("Niagara", true)
            )
        );
        let empty = "{\n    \"Plugins\": []\n}";
        assert_eq!(
            enable_plugin(empty, "Niagara").as_deref(),
            Some(
                "{\n    \"Plugins\": [\n        {\n            \"Name\": \"Niagara\",\n            \"Enabled\": true\n        }\n    ]\n}"
            )
        );
        for text in [both.as_str(), with.as_str(), "{}"] {
            let text = enable_plugin(text, "Other").unwrap();
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            let plugins = value["Plugins"].as_array().unwrap();
            assert_eq!(plugins.last().unwrap()["Name"], "Other");
        }
    }
}
