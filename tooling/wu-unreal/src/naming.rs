//! Unreal's naming conventions: names for extracted variables, and what
//! clang-tidy's naming check cannot tell about booleans and type prefixes.

use crate::code_index::resolver::Document;
use crate::code_index::scanner::{
    Token, TokenKind, column_at, matching_angle_backwards, matching_bracket,
    matching_bracket_backwards, tokenize,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The clang-tidy check that reports the other names.
pub const TIDY_CHECK: &str = "readability-identifier-naming";
/// What clangd calls the variables and functions that it extracts.
pub const EXTRACTED_VARIABLE: &str = "placeholder";
pub const EXTRACTED_FUNCTION: &str = "extracted";

/// Starts of functions that return a `bool`.
const QUESTIONS: &[&str] = &[
    "Is", "Has", "Have", "Can", "Should", "Was", "Were", "Are", "Does", "Did", "Will", "Needs",
    "Contains", "Supports", "Allows", "Equals",
];
/// Names that say nothing without the object they are called on.
const WRAPPERS: &[&str] = &[
    "Get",
    "Pin",
    "ToSharedRef",
    "ToSharedPtr",
    "AsShared",
    "Value",
];
const WITHOUT_TYPE_NAME: &[&str] = &["static_cast", "const_cast", "reinterpret_cast"];
/// Folders whose code is not the project's own.
const SKIPPED_FOLDERS: &[&str] = &["ThirdParty", "Intermediate"];

/// The `.clangd` rule that turns the check on for the project at `project_dir`.
pub fn clangd_config(project_dir: &Path) -> String {
    const VARIABLE: &str = "([A-Z]|b[A-Z0-9]|_)[A-Za-z0-9_]*|[a-z]";
    const FUNCTION: &str =
        "([A-Z]|_|exec[A-Z])[A-Za-z0-9_]*|begin|end|rbegin|rend|size|data|swap|get|main";
    const TYPE: &str = "([UAFTSIEC][A-Z0-9]|_|[A-Z]_)[A-Za-z0-9_]*";
    const ENUM: &str = "(E[A-Z0-9]|_|[A-Z]_)[A-Za-z0-9_]*";
    const OTHER: &str = "([A-Z]|_)[A-Za-z0-9_]*";
    let mut config = format!(
        "---\n# Unreal's naming conventions. `wu-unreal setup --naming-warnings off` removes this.\n\
         If:\n  PathExclude:\n    - .*/({})/.*\n{}Diagnostics:\n  ClangTidy:\n    Add: {TIDY_CHECK}\n    CheckOptions:\n",
        SKIPPED_FOLDERS.join("|"),
        bought_plugins(&project_dir.join("Plugins"), 5)
            .iter()
            .filter_map(|folder| folder.strip_prefix(project_dir).ok())
            .map(|folder| {
                let folder = folder.to_string_lossy().replace('\\', "/");
                format!(
                    "    - '(.*/)?{}/.*'\n",
                    regex_literal(&folder).replace('\'', "''")
                )
            })
            .collect::<String>()
    );
    for (kind, accepted, prefix) in [
        ("Variable", VARIABLE, ""),
        ("Member", VARIABLE, ""),
        ("Parameter", VARIABLE, ""),
        ("Function", FUNCTION, ""),
        ("Method", FUNCTION, ""),
        ("Class", TYPE, "F"),
        ("Struct", TYPE, "F"),
        ("Union", TYPE, "F"),
        ("Enum", ENUM, "E"),
        ("EnumConstant", OTHER, ""),
        ("Namespace", OTHER, ""),
        ("TypeAlias", OTHER, ""),
        ("Typedef", OTHER, ""),
        ("TemplateParameter", OTHER, ""),
    ] {
        config.push_str(&format!("      {TIDY_CHECK}.{kind}Case: CamelCase\n"));
        // The check anchors this without brackets of its own.
        config.push_str(&format!(
            "      {TIDY_CHECK}.{kind}IgnoredRegexp: '({accepted})'\n"
        ));
        if !prefix.is_empty() {
            config.push_str(&format!("      {TIDY_CHECK}.{kind}Prefix: {prefix}\n"));
        }
    }
    config
}

/// `text` as a regular expression that matches only itself.
pub fn regex_literal(text: &str) -> String {
    let mut pattern = String::new();
    for character in text.chars() {
        if r".+*?()[]{}^$|\".contains(character) {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern
}

/// Folders of the plugins under `folder` that came from Epic's store.
fn bought_plugins(folder: &Path, depth: usize) -> Vec<PathBuf> {
    let Some(Ok(entries)) = (depth > 0).then(|| std::fs::read_dir(folder)) else {
        return Vec::new();
    };
    let paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    if let Some(descriptor) = paths.iter().find(|path| is_plugin_descriptor(path)) {
        return if is_bought(descriptor) {
            vec![folder.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    let mut found: Vec<PathBuf> = paths
        .iter()
        .filter(|path| path.is_dir())
        .flat_map(|path| bought_plugins(path, depth - 1))
        .collect();
    found.sort();
    found
}

fn is_plugin_descriptor(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("uplugin"))
}

/// The launcher marks what it installs, and plugins copied by hand often still
/// have their address in the store.
fn is_bought(descriptor: &Path) -> bool {
    let Ok(contents) = std::fs::read_to_string(descriptor) else {
        return false;
    };
    let Ok(descriptor) =
        serde_json_lenient::from_str::<Value>(contents.trim_start_matches('\u{feff}'))
    else {
        return false;
    };
    let has_address = |key: &str| {
        descriptor
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|address| !address.is_empty())
    };
    descriptor.get("Installed") == Some(&json!(true))
        || has_address("MarketplaceURL")
        || has_address("FabURL")
}

fn is_in_bought_plugin(project_dir: &Path, path: &str) -> bool {
    Path::new(path)
        .ancestors()
        .skip(1)
        .take_while(|folder| *folder != project_dir)
        .filter_map(|folder| std::fs::read_dir(folder).ok())
        .find_map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .find(|path| is_plugin_descriptor(path))
        })
        .is_some_and(|descriptor| is_bought(&descriptor))
}

/// Whether the project at `project_dir` warns about names in the file at `path`.
pub fn is_checked(project_dir: &Path, path: &str) -> bool {
    let project = crate::code_index::normalize(project_dir);
    crate::code_index::is_under(path, &project)
        && !path.split('/').any(|folder| {
            SKIPPED_FOLDERS
                .iter()
                .any(|skipped| folder.eq_ignore_ascii_case(skipped))
        })
        && std::fs::read_to_string(project_dir.join(".clangd"))
            .is_ok_and(|config| config.contains(TIDY_CHECK))
        && !is_in_bought_plugin(Path::new(&project), path)
}

/// A boolean whose name lacks the `b`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BooleanName {
    pub line: u32,
    pub column: u32,
    pub name: String,
}

impl BooleanName {
    pub fn new_name(&self) -> String {
        boolean_name(&self.name)
    }

    fn range(&self) -> Value {
        json!({
            "start": { "line": self.line, "character": self.column },
            "end": { "line": self.line, "character": self.column as usize + self.name.len() },
        })
    }

    pub fn diagnostic(&self) -> Value {
        json!({
            "range": self.range(),
            "severity": 2,
            "source": "unreal",
            "code": "naming",
            "message": format!(
                "Booleans start with b in Unreal: '{}' should be '{}'",
                self.name,
                self.new_name()
            ),
        })
    }

    /// The quick fix, in the form of clangd's own for the other names.
    pub fn fix(&self, uri: &str) -> Value {
        let title = format!("change '{}' to '{}'", self.name, self.new_name());
        json!({
            "title": title,
            "kind": "quickfix",
            "isPreferred": true,
            "diagnostics": [self.diagnostic()],
            "command": {
                "title": title,
                "command": RENAME_COMMAND,
                "arguments": [{
                    "textDocument": { "uri": uri },
                    "position": { "line": self.line, "character": self.column },
                    "newName": self.new_name(),
                }],
            },
        })
    }
}

/// clangd's command behind the fix for a name.
pub const RENAME_COMMAND: &str = "clangd.applyRename";

/// Finds the booleans without a `b`. clang-tidy has no rule for one type alone.
pub fn misnamed_booleans(source: &str) -> Vec<BooleanName> {
    let bytes = source.as_bytes();
    let (tokens, _) = tokenize(bytes);
    let text = |index: usize| tokens.get(index).map_or("", |token| token.text(bytes));
    let is = |index: usize, byte: u8| tokens.get(index).is_some_and(|token| token.is(byte));
    let mut found = Vec::new();
    for index in 0..tokens.len() {
        let name_index = match text(index) {
            "bool" => {
                let mut next = index + 1;
                while text(next) == "const" || is(next, b'&') {
                    next += 1;
                }
                next
            }
            // `uint8 bIsOpen : 1;`
            "uint8" | "uint32" if is(index + 2, b':') && text(index + 3) == "1" => index + 1,
            _ => continue,
        };
        let Some(token) = tokens.get(name_index).filter(|token| token.is_identifier()) else {
            continue;
        };
        let is_variable = [b'=', b';', b',', b')', b'{', b':', b'[']
            .iter()
            .any(|byte| is(name_index + 1, *byte));
        let name = token.text(bytes);
        // `GIsEditor` is how globals are named, and traits have a `Value`.
        let is_trait =
            name.eq_ignore_ascii_case("value") && text(index.wrapping_sub(1)) == "constexpr";
        if !is_variable
            || is_trait
            || name.len() == 1
            || name.starts_with('_')
            || !name.is_ascii()
            || follows(name, "b")
            || follows(name, "G")
            || crate::code_index::scanner::is_keyword(name.as_bytes())
            || line_at(source, token.start).contains("NOLINT")
        {
            continue;
        }
        found.push(BooleanName {
            line: token.line,
            column: column_at(bytes, token.start),
            name: name.to_string(),
        });
    }
    found
}

/// Whether clang-tidy reports a name that is not in the text there. `GENERATED_BODY()`
/// gets such a report for every function that Blueprints can call.
fn is_made_by_macro(diagnostic: &Value) -> bool {
    let column = |end: &str| {
        diagnostic
            .pointer(&format!("/range/{end}/character"))?
            .as_u64()
    };
    let name = diagnostic
        .get("message")
        .and_then(Value::as_str)
        .and_then(|message| message.split('\'').nth(1));
    let (Some(name), Some(start), Some(end)) = (name, column("start"), column("end")) else {
        return false;
    };
    end.checked_sub(start) != Some(name.encode_utf16().count() as u64)
}

/// Adds the booleans to clangd's diagnostics for the same text.
pub fn add_diagnostics(diagnostics: &mut Vec<Value>, booleans: &[BooleanName]) {
    // clang-tidy would only ask for a capital letter.
    diagnostics.retain(|diagnostic| {
        diagnostic.get("code").and_then(Value::as_str) != Some(TIDY_CHECK)
            || !is_made_by_macro(diagnostic)
                && !booleans
                    .iter()
                    .any(|boolean| diagnostic.get("range") == Some(&boolean.range()))
    });
    diagnostics.extend(booleans.iter().map(BooleanName::diagnostic));
}

/// Corrects clangd's fix for a name. clang-tidy does not look at what a type
/// derives from and turns `Foo` into `FOo`, and the fix's title only says what it
/// changes when there is one use.
pub fn correct_fix(document: &Document, name_token: usize, fix: &mut Value) {
    let new_name = type_name(document, name_token).or_else(|| {
        let name = fix.pointer("/command/arguments/0/newName")?.as_str()?;
        Some(name.to_string())
    });
    let Some(new_name) = new_name else {
        return;
    };
    let title = format!("change '{}' to '{new_name}'", document.name(name_token));
    fix["title"] = json!(title);
    fix["command"]["title"] = json!(title);
    fix["command"]["arguments"][0]["newName"] = json!(new_name);
}

/// The name that a `class`, `struct`, `union` or `enum` declared here should have.
fn type_name(document: &Document, name_token: usize) -> Option<String> {
    let text = |index: usize| {
        document
            .token(index)
            .map_or("", |token| token.text(&document.source))
    };
    // Past `GAME_API` and `alignas(16)`.
    let keyword = (name_token.saturating_sub(6)..name_token)
        .rev()
        .take_while(|index| !matches!(text(*index), ";" | "{" | "}" | "," | "<"))
        .find(|index| matches!(text(*index), "class" | "struct" | "union" | "enum"))?;
    let before = keyword.checked_sub(1).map_or("", text);
    let prefix = if text(keyword) == "enum" || before == "enum" {
        "E"
    } else if before == ">" {
        "T"
    } else {
        let mut next = name_token + 1;
        if text(next) == "final" {
            next += 1;
        }
        if text(next) == ":" {
            next += 1;
        }
        while matches!(text(next), "public" | "protected" | "private" | "virtual") {
            next += 1;
        }
        ["U", "A", "S"]
            .into_iter()
            .find(|prefix| follows(text(next), prefix))
            .unwrap_or("F")
    };
    Some(format!(
        "{prefix}{}",
        capitalized(document.name(name_token))
    ))
}

/// What the name of an extracted variable is made from.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Suggestion {
    /// Without the `b` of a boolean.
    words: String,
    /// What `words` belongs to, for when `words` alone is taken.
    owner: String,
    pub is_boolean: bool,
    /// Offset in the expression of the name that decides its type.
    pub type_from: Option<usize>,
}

impl Suggestion {
    /// The first name that is not taken.
    pub fn name(&self, is_taken: impl Fn(&str) -> bool) -> String {
        let finished = |words: &str| {
            if self.is_boolean {
                boolean_name(words)
            } else {
                words.to_string()
            }
        };
        let words = if !self.words.is_empty() {
            self.words.as_str()
        } else if self.is_boolean {
            "Result"
        } else {
            "Value"
        };
        let name = finished(words);
        if !is_taken(&name) {
            return name;
        }
        // Often a member of this class, which the variable would hide: an error in Unreal.
        let owner = if self.owner.is_empty() {
            "My"
        } else {
            &self.owner
        };
        let owned = finished(&format!("{owner}{words}"));
        if !is_taken(&owned) {
            return owned;
        }
        (2..)
            .map(|number| format!("{name}{number}"))
            .find(|name| !is_taken(name))
            .unwrap_or(name)
    }
}

/// Names the value of an expression after the function, member or type in it.
pub fn suggest(expression: &str) -> Suggestion {
    let bytes = expression.as_bytes();
    let (tokens, _) = tokenize(bytes);
    suggest_for(&tokens, bytes)
}

fn suggest_for(tokens: &[Token], source: &[u8]) -> Suggestion {
    let text = |index: usize| tokens.get(index).map_or("", |token| token.text(source));
    let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else {
        return Suggestion::default();
    };
    if first.is(b'(') && matching_bracket(tokens, 0) == tokens.len() - 1 {
        return suggest_for(&tokens[1..tokens.len() - 1], source);
    }
    if first.is(b'!') && !has_operator(&tokens[1..], source) {
        let inner = suggest_for(&tokens[1..], source);
        let words = inner.words.strip_prefix("Is").unwrap_or(&inner.words);
        return Suggestion {
            words: if words.is_empty() {
                String::new()
            } else {
                format!("Not{words}")
            },
            is_boolean: true,
            ..Suggestion::default()
        };
    }
    if has_operator(tokens, source) {
        return Suggestion {
            is_boolean: is_condition(tokens, source),
            ..Suggestion::default()
        };
    }
    // `&Door`, `*Door`
    if first.is(b'&') || first.is(b'*') || first.is(b'-') {
        return suggest_for(&tokens[1..], source);
    }
    if tokens.len() == 1 && matches!(text(0), "true" | "false") {
        return Suggestion {
            is_boolean: true,
            ..Suggestion::default()
        };
    }
    if tokens.iter().any(|token| token.kind == TokenKind::String)
        && (tokens.len() == 1 || matches!(text(0), "TEXT" | "LOCTEXT" | "NSLOCTEXT" | "INVTEXT"))
    {
        return Suggestion {
            words: "Text".into(),
            ..Suggestion::default()
        };
    }

    // From the end: `Name`, `Name(…)`, `Name<Type>(…)` or `Name[…]`.
    let mut end = tokens.len() - 1;
    let mut arguments = None;
    let mut is_element = false;
    if last.is(b']') || last.is(b')') || last.is(b'}') {
        let Some(open) = matching_bracket_backwards(tokens, end) else {
            return Suggestion::default();
        };
        is_element = last.is(b']');
        if !is_element {
            arguments = tokens.get(open + 1..end);
        }
        let Some(before) = open.checked_sub(1) else {
            return Suggestion::default();
        };
        end = before;
    }
    let mut type_argument = None;
    if tokens[end].is(b'>') {
        let Some(open) = matching_angle_backwards(tokens, end).filter(|open| *open > 0) else {
            return Suggestion::default();
        };
        type_argument = tokens[open + 1..end]
            .iter()
            .rfind(|token| {
                token.is_identifier() && !matches!(token.text(source), "const" | "class" | "struct")
            })
            .map(|token| token.text(source));
        end = open - 1;
    }
    let name_token = &tokens[end];
    if !name_token.is_identifier() {
        return Suggestion::default();
    }
    let name = name_token.text(source);
    let is_member = end
        .checked_sub(1)
        .is_some_and(|before| tokens[before].is(b'.') || tokens[before].kind == TokenKind::Arrow);
    let object = if is_member {
        suggest_for(&tokens[..end - 1], source)
    } else {
        Suggestion::default()
    };
    let suggestion = |words: &str, owner: String, is_boolean: bool| Suggestion {
        // `Range.X`
        words: if words.len() == 1 {
            format!("{owner}{}", capitalized(words))
        } else {
            capitalized(words)
        },
        owner,
        is_boolean,
        type_from: Some(name_token.start),
    };

    if let Some(type_name) = type_argument {
        if WITHOUT_TYPE_NAME.contains(&name)
            && let Some(arguments) = arguments
        {
            let inner = suggest_for(arguments, source);
            return Suggestion {
                is_boolean: type_name == "bool",
                type_from: None,
                ..inner
            };
        }
        if type_name == "bool" {
            return suggestion(name, object.words, true);
        }
        let has_prefix = ["U", "A", "F", "T", "S", "I", "E"]
            .iter()
            .any(|prefix| follows(type_name, prefix));
        let words = if has_prefix {
            &type_name[1..]
        } else {
            type_name
        };
        return suggestion(words, object.words, false);
    }
    if is_element {
        let inner = suggest_for(&tokens[..=end], source);
        let words = singular(&inner.words);
        return Suggestion {
            words,
            owner: inner.owner,
            is_boolean: false,
            // The array's type is not its element's.
            type_from: None,
        };
    }
    if arguments.is_none() {
        let is_boolean = follows(name, "b");
        let words = if is_boolean { &name[1..] } else { name };
        if words == "this" {
            return Suggestion {
                words: "This".into(),
                ..Suggestion::default()
            };
        }
        return suggestion(words, object.words, is_boolean);
    }
    if is_member && WRAPPERS.contains(&name) {
        return Suggestion {
            type_from: Some(name_token.start),
            is_boolean: false,
            ..object
        };
    }
    if QUESTIONS.iter().any(|question| {
        name.strip_prefix(question)
            .is_some_and(|rest| !rest.starts_with(|next: char| next.is_ascii_lowercase()))
    }) {
        return suggestion(name, object.words, true);
    }
    if name == "Num" {
        // `Doors.Num()`
        return suggestion("Num", String::new(), false).joined(&object.words);
    }
    let words = [
        "GetOrCreate",
        "FindOrAdd",
        "Get",
        "Find",
        "Make",
        "Create",
        "Calculate",
        "Compute",
        "Load",
        "K2_Get",
    ]
    .into_iter()
    .find_map(|verb| {
        name.strip_prefix(verb)
            .filter(|rest| rest.starts_with(|next: char| next.is_ascii_uppercase()))
    })
    .unwrap_or(name);
    // `FVector(0, 0, 1)`
    suggestion(without_type_prefix(words), object.words, false)
}

impl Suggestion {
    fn joined(mut self, after: &str) -> Self {
        self.words.push_str(after);
        self
    }
}

/// Whether a binary or ternary operator stands outside all brackets.
fn has_operator(tokens: &[Token], source: &[u8]) -> bool {
    top_level(tokens, source).any(|(index, token)| {
        index > 0
            && match token.kind {
                TokenKind::Operator => !matches!(token.text(source), "++" | "--"),
                TokenKind::Punctuation(byte) => {
                    b"+-*/%&|^?<>=".contains(&byte)
                        // `-1` after another operator
                        && !matches!(tokens[index - 1].kind, TokenKind::Operator)
                }
                _ => false,
            }
    })
}

fn is_condition(tokens: &[Token], source: &[u8]) -> bool {
    let mut is_condition = false;
    for (_, token) in top_level(tokens, source) {
        match token.text(source) {
            // The result has the type of either branch.
            "?" => return false,
            "&&" | "||" | "==" | "!=" | "<=" | ">=" | "<" | ">" => is_condition = true,
            _ => {}
        }
    }
    is_condition
}

/// The tokens outside brackets and template arguments.
fn top_level<'a>(
    tokens: &'a [Token],
    source: &'a [u8],
) -> impl Iterator<Item = (usize, &'a Token)> {
    let mut skip_to = 0;
    tokens.iter().enumerate().filter(move |(index, token)| {
        if *index < skip_to {
            return false;
        }
        if token.is(b'(') || token.is(b'[') || token.is(b'{') {
            skip_to = matching_bracket(tokens, *index) + 1;
            return false;
        }
        // Only a call follows template arguments here: `Cast<AActor>(Other)`.
        if token.is(b'<')
            && let Some(close) = crate::code_index::scanner::matching_angle(tokens, *index)
            && tokens
                .get(close + 1)
                .is_some_and(|next| next.is(b'(') || next.kind == TokenKind::PathSeparator)
            && !tokens[*index..close]
                .iter()
                .any(|token| matches!(token.text(source), "&&" | "||"))
        {
            skip_to = close + 1;
            return false;
        }
        true
    })
}

/// Whether `name` is `prefix` and then a new word.
fn follows(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|rest| {
        rest.starts_with(|next: char| next.is_ascii_uppercase() || next.is_ascii_digit())
    })
}

fn without_type_prefix(name: &str) -> &str {
    let is_type = ["U", "A", "F", "T", "S", "I", "E"].iter().any(|prefix| {
        // Not `AIController` or `UVScale`.
        follows(name, prefix) && name[2..].starts_with(|next: char| next.is_ascii_lowercase())
    });
    if is_type { &name[1..] } else { name }
}

/// `max_health` and `maxHealth` as `MaxHealth`.
fn capitalized(name: &str) -> String {
    name.split('_')
        .map(|word| {
            let mut characters = word.chars();
            characters.next().map_or_else(String::new, |first| {
                first.to_ascii_uppercase().to_string() + characters.as_str()
            })
        })
        .collect()
}

fn boolean_name(name: &str) -> String {
    format!("b{}", capitalized(name))
}

fn singular(name: &str) -> String {
    if let Some(stem) = name.strip_suffix("ies") {
        format!("{stem}y")
    } else if let Some(stem) = name.strip_suffix('s').filter(|stem| !stem.ends_with('s')) {
        stem.to_string()
    } else if name.is_empty() {
        String::new()
    } else {
        format!("{name}Element")
    }
}

fn line_at(source: &str, offset: usize) -> &str {
    let start = source[..offset].rfind('\n').map_or(0, |end| end + 1);
    source[start..].lines().next().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(expression: &str) -> String {
        suggest(expression).name(|_| false)
    }

    #[test]
    fn names_expressions() {
        for (expression, name) in [
            ("GetActorLocation()", "ActorLocation"),
            ("Other->GetActorLocation().Size()", "Size"),
            ("Other->Health", "Health"),
            ("Other->max_health", "MaxHealth"),
            ("GetWorld()->GetTimerManager()", "TimerManager"),
            ("Cast<AMyPawn>(Other)", "MyPawn"),
            ("Cast<const AMyPawn>(Other->GetOwner())", "MyPawn"),
            ("Cast<AAIController>(GetController())", "AIController"),
            (
                "NewObject<UDoorComponent>(this, TEXT(\"Door\"))",
                "DoorComponent",
            ),
            (
                "Actor->FindComponentByClass<UMeshComponent>()",
                "MeshComponent",
            ),
            ("FMath::Max(A, B)", "Max"),
            ("FVector(0.f, 0.f, 1.f)", "Vector"),
            ("Doors[Index]", "Door"),
            ("Enemies[0]", "Enemy"),
            ("Doors.Num()", "NumDoors"),
            ("WeakDoor.Get()", "WeakDoor"),
            ("static_cast<int32>(Speed)", "Speed"),
            ("(Speed)", "Speed"),
            ("&Door", "Door"),
            ("Speed * 2", "Value"),
            ("-1", "Value"),
            ("StackRange.X", "StackRangeX"),
            ("CalculateValue()", "Value"),
            ("TEXT(\"a\")", "Text"),
            ("Health <= 0 && !bDead", "bResult"),
            ("Health > 0 ? A : B", "Value"),
            ("Cast<A>(B) != nullptr", "bResult"),
            ("IsValid(Other)", "bIsValid"),
            ("Other->IsHidden()", "bIsHidden"),
            ("!Other->IsHidden()", "bNotHidden"),
            ("Issue()", "Issue"),
            ("Door->bOpen", "bOpen"),
            ("true", "bResult"),
            ("[this](int32 Index) { return Index > 1; }", "Value"),
            ("", "Value"),
        ] {
            assert_eq!(named(expression), name, "{expression}");
        }
    }

    #[test]
    fn avoids_taken_names() {
        let taken = |taken: &'static [&'static str]| move |name: &str| taken.contains(&name);
        let health = suggest("Target->Health");
        assert_eq!(health.name(taken(&["Health"])), "TargetHealth");
        assert_eq!(health.name(taken(&["Health", "TargetHealth"])), "Health2");
        assert_eq!(suggest("GetOwner()").name(taken(&["Owner"])), "MyOwner");
        let open = suggest("Door->bOpen");
        assert_eq!(open.name(taken(&["bOpen"])), "bDoorOpen");
    }

    #[test]
    fn finds_booleans_without_prefix() {
        let source = "bool IsDead = false;\n\
            bool bAlive; bool GIsEditor; bool x;\n\
            \tuint8 open : 1; uint8 Count : 4; uint8 bBit:1;\n\
            bool IsOpen() const; bool AFoo::IsOpen(bool Force, const bool& bOut, bool& Out) {}\n\
            TFunction<bool(int32)> Check; static constexpr bool Value = true;\n\
            // bool InComment;\n\
            bool Kept; // NOLINT\n\
            TArray<bool> Flags;";
        let found: Vec<_> = misnamed_booleans(source)
            .into_iter()
            .map(|found| (found.line, found.column, found.new_name()))
            .collect();
        assert_eq!(
            found,
            [
                (0, 5, "bIsDead".to_string()),
                (2, 7, "bOpen".to_string()),
                (3, 44, "bForce".to_string()),
                (3, 75, "bOut".to_string()),
            ]
        );
    }

    #[test]
    fn boolean_replaces_clang_tidys_report() {
        let booleans = misnamed_booleans("bool dead;");
        let report = |character: u32, end: u32| {
            json!({
                "code": TIDY_CHECK,
                "range": {
                    "start": { "line": 0, "character": character },
                    "end": { "line": 0, "character": end },
                },
            })
        };
        let mut diagnostics = vec![report(5, 9), report(12, 14)];
        add_diagnostics(&mut diagnostics, &booleans);
        assert_eq!(diagnostics, [report(12, 14), booleans[0].diagnostic()]);
    }

    #[test]
    fn leaves_out_bought_plugins() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        for (plugin, descriptor) in [
            ("Mine", r#"{"Installed": false, "MarketplaceURL": ""}"#),
            ("Store/A+B", r#"{"Installed": true}"#),
            ("Copied", "\u{feff}{\"MarketplaceURL\": \"com.epicgames\",}"),
        ] {
            let folder = root.join("Plugins").join(plugin);
            std::fs::create_dir_all(folder.join("Source")).unwrap();
            std::fs::write(folder.join("X.uplugin"), descriptor).unwrap();
        }
        let config = clangd_config(root);
        assert!(config.contains("'(.*/)?Plugins/Copied/.*'\n"), "{config}");
        assert!(config.contains(r"'(.*/)?Plugins/Store/A\+B/.*'"));
        assert!(!config.contains("Mine"));

        std::fs::write(root.join(".clangd"), config).unwrap();
        let is_checked =
            |path: &str| is_checked(root, &crate::code_index::normalize(&root.join(path)));
        assert!(is_checked("Source/Game/A.h"));
        assert!(!is_checked("Source/thirdparty/A.h"));
        assert!(is_checked("Plugins/Mine/Source/A.h"));
        assert!(!is_checked("Plugins/Store/A+B/Source/A.h"));
        assert!(!is_checked("Plugins/Copied/Source/A.h"));
    }

    #[test]
    fn names_made_by_macros_are_not_reported() {
        let report = |name: &str, end: u32| {
            json!({
                "code": TIDY_CHECK,
                "message": format!("Invalid case style for method '{name}' (fix available)"),
                "range": {
                    "start": { "line": 3, "character": 1 },
                    "end": { "line": 3, "character": end },
                },
            })
        };
        let mut diagnostics = vec![report("spawn", 15), report("health", 7)];
        add_diagnostics(&mut diagnostics, &[]);
        assert_eq!(diagnostics, [report("health", 7)]);
    }

    #[test]
    fn types_get_the_prefix_of_their_base() {
        for (source, name, expected) in [
            ("class Foo {};", "Foo", "FFoo"),
            (
                "UCLASS() class GAME_API Door : public AActor {};",
                "Door",
                "ADoor",
            ),
            ("class Door final : public UObject {};", "Door", "UDoor"),
            ("struct door : IDoor {};", "door", "FDoor"),
            ("template<class T> class Box {};", "Box", "TBox"),
            ("enum class Event : uint8 {};", "Event", "EEvent"),
            ("enum Color {};", "Color", "EColor"),
        ] {
            let document = Document::new("/File.h".into(), source.into());
            let token = document.token_at(source.find(name).unwrap()).unwrap();
            assert_eq!(
                type_name(&document, token).as_deref(),
                Some(expected),
                "{source}"
            );
        }
    }
}
