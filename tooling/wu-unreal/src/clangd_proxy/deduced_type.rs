//! "Replace with deduced type" writes the name that Unreal's own code uses for a
//! type, such as `ItElementType` or `TBox<double>`, which often means nothing
//! where the variable is.

use super::tweaks::{edit, position_at, range_of};
use super::{Proxy, path_of};
use crate::code_index::resolver::{Document, Resolver, TypeScope};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;

/// Names from inside Unreal's templates.
const NAMES_IN_TEMPLATES: &[&str] = &[
    "ElementType",
    "InElementType",
    "ItElementType",
    "KeyType",
    "RetValType",
    "TConstIterator",
    "TIterator",
    "ValueType",
];

/// From `Math/MathFwd.h`: the template, its arguments, and the name to use.
const MATH_TYPES: &[(&str, &str, &str)] = &[
    ("TBox", "double", "FBox"),
    ("TBox", "float", "FBox3f"),
    ("TBox2", "double", "FBox2D"),
    ("TBox2", "float", "FBox2f"),
    ("TBoxSphereBounds", "double, double", "FBoxSphereBounds"),
    (
        "TBoxSphereBounds",
        "double, float",
        "FCompactBoxSphereBounds",
    ),
    ("TBoxSphereBounds", "double", "FBoxSphereBounds"),
    ("TBoxSphereBounds", "float, float", "FBoxSphereBounds3f"),
    ("TBoxSphereBounds", "float", "FBoxSphereBounds3f"),
    ("TIntPoint", "int32", "FIntPoint"),
    ("TIntPoint", "int64", "FInt64Point"),
    ("TIntPoint", "uint32", "FUintPoint"),
    ("TIntPoint", "uint64", "FUint64Point"),
    ("TIntRect", "int32", "FIntRect"),
    ("TIntRect", "int64", "FInt64Rect"),
    ("TIntRect", "uint32", "FUintRect"),
    ("TIntRect", "uint64", "FUint64Rect"),
    ("TIntVector2", "int32", "FIntVector2"),
    ("TIntVector2", "int64", "FInt64Vector2"),
    ("TIntVector2", "uint32", "FUintVector2"),
    ("TIntVector2", "uint64", "FUint64Vector2"),
    ("TIntVector3", "int32", "FIntVector"),
    ("TIntVector3", "int64", "FInt64Vector3"),
    ("TIntVector3", "uint32", "FUintVector3"),
    ("TIntVector3", "uint64", "FUint64Vector3"),
    ("TIntVector4", "int32", "FIntVector4"),
    ("TIntVector4", "int64", "FInt64Vector4"),
    ("TIntVector4", "uint32", "FUintVector4"),
    ("TIntVector4", "uint64", "FUint64Vector4"),
    ("TMatrix", "double", "FMatrix"),
    ("TMatrix", "float", "FMatrix44f"),
    ("TPlane", "double", "FPlane"),
    ("TPlane", "float", "FPlane4f"),
    ("TQuat", "double", "FQuat"),
    ("TQuat", "float", "FQuat4f"),
    ("TRay", "double", "FRay"),
    ("TRay", "float", "FRay3f"),
    ("TRotator", "double", "FRotator"),
    ("TRotator", "float", "FRotator3f"),
    ("TSphere", "double", "FSphere"),
    ("TSphere", "float", "FSphere3f"),
    ("TTransform", "double", "FTransform"),
    ("TTransform", "float", "FTransform3f"),
    ("TVector", "double", "FVector"),
    ("TVector", "float", "FVector3f"),
    ("TVector2", "double", "FVector2D"),
    ("TVector2", "float", "FVector2f"),
    ("TVector4", "double", "FVector4"),
    ("TVector4", "float", "FVector4f"),
];

impl Proxy {
    /// Makes clangd's edit name a type that compiles at the variable. Without such
    /// a name, no edits are left and the user is told why.
    pub(super) fn correct_deduced_type(
        &self,
        uri: &str,
        path: &str,
        text: &str,
        edits: &mut Vec<Value>,
        has_format_file: bool,
    ) {
        let Some((index, place, printed)) = edits.iter().enumerate().find_map(|(index, edit)| {
            let place = Place::find(text, range_of(text, edit)?)?;
            Some((index, place, one_line(edit.get("newText")?.as_str()?)))
        }) else {
            return;
        };
        // clangd wraps and spaces out `(lambda at Door.cpp:5:3)`.
        if printed.replace(' ', "").contains("(lambda") {
            self.warn("This is a lambda, and the type of a lambda has no name.");
            edits.clear();
            return;
        }
        let Some(type_name) = self.type_name(uri, path, text, &place, &printed) else {
            self.warn(&format!(
                "The type is called {printed} inside other code, and wu found no name for it \
                 that compiles here."
            ));
            edits.clear();
            return;
        };
        let (range, new_text) = place.replacement(text, &type_name, printed.ends_with('&'));
        let without_spaces = |text: &str| text.replace(' ', "");
        let is_as_printed =
            range == place.auto && without_spaces(&new_text) == without_spaces(&printed);
        if !has_format_file {
            // Anything else is LLVM's style for other code.
            *edits = vec![edit(text, range, &new_text)];
        } else if !is_as_printed {
            edits[index] = edit(text, range, &new_text);
        }
    }

    fn type_name(
        &self,
        uri: &str,
        path: &str,
        text: &str,
        place: &Place,
        printed: &str,
    ) -> Option<String> {
        let document = Document::new(path.into(), text.as_bytes().to_vec());
        let definitions = place
            .name
            .map(|name| self.type_definitions(uri, text, name))
            .unwrap_or_default();
        let usable = |type_name: &str, definitions: &[(String, u32)]| {
            let offset = place.auto.start;
            let type_name = with_unreal_names(type_name);
            self.with_usable_names(&document, offset, &type_name, definitions)
        };
        let printed = printed.trim_end_matches(['&', ' ']);
        if let Some(type_name) = usable(printed, &definitions) {
            return Some(type_name);
        }
        if matches!(printed, "TIterator" | "TConstIterator")
            && let Some((offset, is_pointer)) = container_of_iterator(&text[place.name?..])
            && let Some(container) = self.hovered_type(uri, text, place.name? + offset)
        {
            for container in [Some(container.0), container.1].into_iter().flatten() {
                let container = container.trim_end_matches(['&', ' ']);
                let container = match container.trim_end_matches("const").trim_end() {
                    pointer if is_pointer => match pointer.strip_suffix('*') {
                        Some(container) => container,
                        None => continue,
                    },
                    container => container,
                };
                let container = container.strip_prefix("const ").unwrap_or(container);
                if let Some(container) = usable(container, &[]) {
                    return Some(format!("{container}::{printed}"));
                }
            }
        }
        // The type without the names that stand for it.
        let (_, canonical) = self.hovered_type(uri, text, place.name?)?;
        let canonical = with_unreal_numbers(&place.type_of_auto(&canonical?));
        usable(&canonical, &definitions)
    }

    /// The type of what is at `offset`, and the type behind its name.
    fn hovered_type(
        &self,
        uri: &str,
        text: &str,
        offset: usize,
    ) -> Option<(String, Option<String>)> {
        let answer = self.ask_clangd(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": uri },
                "position": position_at(text, offset),
            }),
        )?;
        parse_hover(answer.pointer("/result/contents/value")?.as_str()?)
    }

    /// The files and lines that define the type of the variable at `offset`.
    fn type_definitions(&self, uri: &str, text: &str, offset: usize) -> Vec<(String, u32)> {
        let answer = self.ask_clangd(
            "textDocument/typeDefinition",
            json!({
                "textDocument": { "uri": uri },
                "position": position_at(text, offset),
            }),
        );
        let locations = answer
            .as_ref()
            .and_then(|answer| answer.get("result")?.as_array());
        locations
            .into_iter()
            .flatten()
            .filter_map(|location| {
                let path = path_of(location.get("uri")?.as_str()?)?;
                let line = location.pointer("/range/start/line")?.as_u64()?;
                Some((path, line as u32))
            })
            .collect()
    }

    /// Puts the namespace or class before names that need it at `offset`. `None`
    /// when a name can't be used there.
    fn with_usable_names(
        &self,
        document: &Document,
        offset: usize,
        type_name: &str,
        definitions: &[(String, u32)],
    ) -> Option<String> {
        let names = unqualified_names(type_name);
        if names
            .iter()
            .any(|range| NAMES_IN_TEMPLATES.contains(&&type_name[range.clone()]))
        {
            return None;
        }
        let scopes = self
            .is_index_ready
            .load(Ordering::Acquire)
            .then(|| {
                self.with_index(|index| {
                    let resolver = Resolver::new(index);
                    names
                        .iter()
                        .map(|range| {
                            resolver.scope_of_type(
                                document,
                                offset,
                                &type_name[range.clone()],
                                definitions,
                            )
                        })
                        .collect::<Vec<_>>()
                })
            })
            .flatten();
        let mut result = type_name.to_string();
        for (range, scope) in names.iter().zip(scopes.unwrap_or_default()).rev() {
            match scope {
                TypeScope::Visible => {}
                TypeScope::Inside(container) => {
                    result.insert_str(range.start, &format!("{container}::"));
                }
                TypeScope::Unclear => return None,
            }
        }
        Some(result)
    }
}

/// Where a variable is declared with `auto`.
struct Place {
    auto: std::ops::Range<usize>,
    /// The `const` in `const auto`.
    const_start: Option<usize>,
    /// Such as `*` or `&`, between `auto` and the name.
    declarator: String,
    name: Option<usize>,
}

impl Place {
    fn find(text: &str, range: std::ops::Range<usize>) -> Option<Self> {
        let old = text.get(range.clone())?;
        if old.trim() != "auto" {
            return None;
        }
        let start = range.start + old.len() - old.trim_start().len();
        let auto = start..start + "auto".len();
        let const_start = text[..start]
            .trim_end()
            .strip_suffix("const")
            .filter(|before| !before.ends_with(is_name_character))
            .map(str::len);
        let mut end = auto.end;
        loop {
            let rest = &text[end..];
            if let Some(rest) = rest.strip_prefix("const")
                && !rest.starts_with(is_name_character)
            {
                end += "const".len();
            } else if let Some(character) = rest
                .chars()
                .next()
                .filter(|character| character.is_whitespace() || "*&".contains(*character))
            {
                end += character.len_utf8();
            } else {
                break;
            }
        }
        Some(Self {
            declarator: text[auto.end..end].split_whitespace().collect(),
            name: text[end..].starts_with(is_name_character).then_some(end),
            auto,
            const_start,
        })
    }

    /// What `auto` stands for, when the variable's type is `variable`.
    fn type_of_auto(&self, variable: &str) -> String {
        let mut type_name = variable.trim_end_matches(['&', ' ']);
        if self.declarator.ends_with("const") {
            type_name = type_name.strip_suffix("const").unwrap_or(type_name).trim();
        }
        for _ in self.declarator.matches('*') {
            type_name = type_name.strip_suffix('*').unwrap_or(type_name).trim();
        }
        if self.const_start.is_some() {
            type_name = type_name
                .strip_suffix("*const")
                .map(|pointee| &type_name[..pointee.len() + 1])
                .or_else(|| type_name.strip_prefix("const "))
                .unwrap_or(type_name);
        }
        type_name.to_string()
    }

    fn replacement(
        &self,
        text: &str,
        type_name: &str,
        is_reference: bool,
    ) -> (std::ops::Range<usize>, String) {
        let mut range = self.auto.clone();
        let mut new_text = type_name.to_string();
        if let Some(start) = self.const_start
            && type_name.ends_with('*')
        {
            // `const auto` is a pointer that is const, not what it points to.
            range.start = start;
            new_text.push_str(" const");
        }
        if is_reference
            && self.declarator.starts_with("&&")
            && let Some(offset) = text[range.end..].find('&')
        {
            // `auto&&` can be `T&`. The second `&` stays.
            range.end += offset + 1;
        }
        (range, new_text)
    }
}

fn is_name_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// clangd breaks long types over lines.
fn one_line(type_name: &str) -> String {
    type_name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Reads `Type: const ItElementType & (aka const TTuple<…> &)`, which has
/// backticks in Markdown.
fn parse_hover(hover: &str) -> Option<(String, Option<String>)> {
    let line = ["Type: ", "→ "]
        .iter()
        .find_map(|start| hover.lines().find_map(|line| line.strip_prefix(start)))?
        .replace('`', "");
    let line = line.trim();
    Some(
        match line
            .strip_suffix(')')
            .and_then(|line| line.split_once(" (aka "))
        {
            Some((type_name, canonical)) => (type_name.to_string(), Some(canonical.to_string())),
            None => (line.to_string(), None),
        },
    )
}

/// From `It = Map.CreateIterator()`, where the name `Map` is, and whether it is a
/// pointer.
fn container_of_iterator(text: &str) -> Option<(usize, bool)> {
    let statement = &text[..text.find([';', '\n'])?];
    let call = statement
        .find("CreateIterator(")
        .or_else(|| statement.find("CreateConstIterator("))?;
    let before = &statement[..call];
    let (container, is_pointer) = match before.strip_suffix("->") {
        Some(container) => (container, true),
        None => (before.strip_suffix('.')?, false),
    };
    let start = container.trim_end_matches(is_name_character).len();
    (start < container.len()).then_some((start, is_pointer))
}

/// Writes a type the way Unreal code does: `FBox`, `TPair<…>`, no default
/// arguments, and pointers by the type.
fn with_unreal_names(type_name: &str) -> String {
    let mut result = String::new();
    let mut rest = type_name.trim();
    while let Some(character) = rest.chars().next() {
        if !is_name_character(character) && !rest.starts_with("::") {
            result.push(character);
            rest = &rest[character.len_utf8()..];
            continue;
        }
        let end = rest
            .find(|character| !is_name_character(character) && character != ':')
            .unwrap_or(rest.len());
        let (path, after) = rest.split_at(end);
        if matches!(path, "class" | "struct" | "union" | "enum") && after.starts_with(' ') {
            rest = after.trim_start();
            continue;
        }
        match template_arguments(after) {
            Some((arguments, after)) => {
                let arguments = arguments.into_iter().map(with_unreal_names).collect();
                result.push_str(&template(path, arguments));
                rest = after;
            }
            None => {
                result.push_str(path);
                rest = after;
            }
        }
    }
    result
        .replace(" *", "*")
        .replace(" &", "&")
        .replace("*const", "* const")
        .replace(" (", "(")
}

/// Splits `<A, B<C>> rest` into its arguments and what follows.
fn template_arguments(text: &str) -> Option<(Vec<&str>, &str)> {
    let mut arguments = Vec::new();
    let mut depth = 0;
    let mut start = 1;
    let mut is_quoted = false;
    for (index, character) in text.char_indices() {
        match character {
            '\'' => is_quoted = !is_quoted,
            _ if is_quoted => {}
            '<' | '(' | '[' | '{' => depth += 1,
            ',' if depth == 1 => {
                arguments.push(text[start..index].trim());
                start = index + 1;
            }
            '>' | ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    arguments.push(text[start..index].trim());
                    return Some((arguments, &text[index + 1..]));
                }
            }
            _ => {}
        }
        if index == 0 && character != '<' {
            return None;
        }
    }
    None
}

fn template(path: &str, mut arguments: Vec<String>) -> String {
    let path = path.trim_start_matches("::");
    let name = path.strip_prefix("UE::Math::").unwrap_or(path);
    if !path.starts_with("std::") {
        for argument in &mut arguments {
            *argument = with_unreal_numbers(argument);
        }
    }
    let list = arguments.join(", ");
    if let Some((_, _, alias)) = MATH_TYPES
        .iter()
        .find(|(template, arguments, _)| *template == name && *arguments == list)
    {
        return alias.to_string();
    }
    match (path, arguments.as_slice()) {
        // What `Cast<To>(From)` returns.
        ("TCopyQualifiersFromTo_T", [from, to]) => {
            return if from.starts_with("const ") && !to.starts_with("const ") {
                format!("const {to}")
            } else {
                to.clone()
            };
        }
        ("TIndexedContainerIterator", [container, ..]) => {
            if let Some(container) = container.strip_prefix("const ")
                && container.starts_with("TArray<")
            {
                return format!("{container}::TConstIterator");
            }
            if container.starts_with("TArray<") {
                return format!("{container}::TIterator");
            }
        }
        ("TSharedPtr" | "TSharedRef" | "TWeakPtr", [_, mode]) => {
            arguments[1] = match mode.as_str() {
                "(ESPMode)'\\x00'" => "ESPMode::NotThreadSafe",
                "(ESPMode)'\\x01'" => "ESPMode::ThreadSafe",
                mode => mode,
            }
            .to_string();
        }
        _ => {}
    }
    while arguments.len() > 1 && is_default(path, &arguments) {
        arguments.pop();
    }
    let path = if path == "TTuple" && arguments.len() == 2 {
        "TPair"
    } else {
        path
    };
    format!("{path}<{}>", arguments.join(", "))
}

/// `int32` for the `int` that it stands for.
fn with_unreal_numbers(type_name: &str) -> String {
    let start = type_name.len() - type_name.trim_start_matches("const ").len();
    let end = type_name.find(['*', '&']).unwrap_or(type_name.len());
    let number = match type_name.get(start..end).unwrap_or_default() {
        "signed char" => "int8",
        "short" => "int16",
        "int" => "int32",
        "long long" => "int64",
        "unsigned char" => "uint8",
        "unsigned short" => "uint16",
        "unsigned int" => "uint32",
        "unsigned long long" => "uint64",
        _ => return type_name.to_string(),
    };
    format!("{}{number}{}", &type_name[..start], &type_name[end..])
}

/// Whether the last argument is what Unreal's template has as its default.
fn is_default(path: &str, arguments: &[String]) -> bool {
    let Some(last) = arguments.last().map(String::as_str) else {
        return false;
    };
    match (path, arguments.len()) {
        ("TArray", 2) => matches!(last, "TSizedDefaultAllocator<32>" | "FDefaultAllocator"),
        ("TSet", 3) | ("TMap" | "TMultiMap", 3) => last == "FDefaultSetAllocator",
        ("TSet", 2) => {
            last == format!("DefaultKeyFuncs<{}>", arguments[0])
                || last == format!("DefaultKeyFuncs<{}, false>", arguments[0])
        }
        ("TMap" | "TMultiMap", 4) => {
            last == format!(
                "TDefaultMapHashableKeyFuncs<{}, {}, {}>",
                arguments[0],
                arguments[1],
                path == "TMultiMap"
            )
        }
        ("TSharedPtr" | "TSharedRef" | "TWeakPtr", 2) => last == "ESPMode::ThreadSafe",
        ("TDelegate" | "TMulticastDelegate", 2) => last == "FDefaultDelegateUserPolicy",
        _ => false,
    }
}

/// The names in `type_name` without a namespace or class before or after them.
fn unqualified_names(type_name: &str) -> Vec<std::ops::Range<usize>> {
    let mut names = Vec::new();
    let mut offset = 0;
    while let Some(character) = type_name[offset..].chars().next() {
        let length = type_name[offset..]
            .find(|character| !is_name_character(character))
            .unwrap_or(type_name.len() - offset);
        if length == 0 {
            offset += character.len_utf8();
            continue;
        }
        let range = offset..offset + length;
        offset = range.end;
        let name = &type_name[range.clone()];
        let is_keyword = matches!(
            name,
            "const"
                | "volatile"
                | "void"
                | "bool"
                | "char"
                | "short"
                | "int"
                | "long"
                | "float"
                | "double"
                | "signed"
                | "unsigned"
                | "true"
                | "false"
        );
        if !is_keyword
            && !character.is_ascii_digit()
            && !type_name[..range.start].ends_with("::")
            && !type_name[range.end..].starts_with("::")
            && !type_name[..range.start].ends_with('\\')
        {
            names.push(range);
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_types_as_unreal_does() {
        for (type_name, expected) in [
            ("TBox<double>", "FBox"),
            ("UE::Math::TIntPoint<int>", "FIntPoint"),
            ("UE::Math::TIntVector3<int32>", "FIntVector"),
            ("Chaos::TBox<double>", "Chaos::TBox<double>"),
            ("TBox<double, 3>", "TBox<double, 3>"),
            ("TTuple<AActor *, int>", "TPair<AActor*, int32>"),
            (
                "TMap<UE::Math::TIntPoint<int>, TArray<UE::Math::TVector<double>, \
                 TSizedDefaultAllocator<32>>, FDefaultSetAllocator, \
                 TDefaultMapHashableKeyFuncs<UE::Math::TIntPoint<int>, \
                 TArray<UE::Math::TVector<double>, TSizedDefaultAllocator<32>>, false>>",
                "TMap<FIntPoint, TArray<FVector>>",
            ),
            (
                "TArray<int, TInlineAllocator<4>>",
                "TArray<int32, TInlineAllocator<4>>",
            ),
            ("const class UEdGraph *", "const UEdGraph*"),
            ("TArray<const unsigned char *>", "TArray<const uint8*>"),
            ("std::vector<int>", "std::vector<int>"),
            (
                "TSharedPtr<SGraphPanel, (ESPMode)'\\x01'>",
                "TSharedPtr<SGraphPanel>",
            ),
            (
                "TSharedPtr<SGraphPanel, (ESPMode)'\\x00'>",
                "TSharedPtr<SGraphPanel, ESPMode::NotThreadSafe>",
            ),
            (
                "TDelegate<void (int, AActor *), FDefaultDelegateUserPolicy>",
                "TDelegate<void(int, AActor*)>",
            ),
            (
                "TCopyQualifiersFromTo_T<const UObject, AActor> *",
                "const AActor*",
            ),
            (
                "TIndexedContainerIterator<const TArray<UAnimSequence *, \
                 TSizedDefaultAllocator<32>>, UAnimSequence *const, int>",
                "TArray<UAnimSequence*>::TConstIterator",
            ),
        ] {
            assert_eq!(with_unreal_names(type_name), expected);
        }
    }

    #[test]
    fn finds_names_that_need_a_scope() {
        let type_name = "TMap<const EState, UE::FFoo*, 32, int>::TIterator";
        let names: Vec<_> = unqualified_names(type_name)
            .into_iter()
            .map(|range| &type_name[range])
            .collect();
        assert_eq!(names, ["TMap", "EState"]);
    }

    #[test]
    fn takes_apart_declarations() {
        for (text, variable, expected) in [
            ("auto X = 1;", "AActor *", "AActor* X = 1;"),
            ("const auto X = 1;", "AActor *const", "AActor* const X = 1;"),
            (
                "const auto& X = 1;",
                "AActor *const &",
                "AActor* const& X = 1;",
            ),
            (
                "const auto& X = 1;",
                "const AActor *const &",
                "const AActor* const& X = 1;",
            ),
            ("const auto &X = 1;", "const FName &", "const FName &X = 1;"),
            ("auto& X = 1;", "const FName &", "const FName& X = 1;"),
            ("auto* X = 1;", "AActor *", "AActor* X = 1;"),
            (
                "const auto* const X = 1;",
                "const AActor *const",
                "const AActor* const X = 1;",
            ),
            ("auto&& X : Y", "FName &", "FName& X : Y"),
            ("auto&& X : Y", "FName &&", "FName&& X : Y"),
        ] {
            let start = text.find("auto").unwrap();
            let place = Place::find(text, start..start + 4).unwrap();
            assert!(text[place.name.unwrap()..].starts_with('X'));
            let type_name = with_unreal_names(&place.type_of_auto(variable));
            let is_reference = variable.ends_with(" &");
            let (range, new_text) = place.replacement(text, &type_name, is_reference);
            let result = format!("{}{new_text}{}", &text[..range.start], &text[range.end..]);
            assert_eq!(result, expected);
        }
        assert!(Place::find("decltype(auto) X", 0..14).is_none());
    }

    #[test]
    fn reads_hovers() {
        let hover = "### variable `Pair`  \n\nType: `const ItElementType & (aka const TTuple<int, \
                     TFunction<void ()>> &)`\n";
        assert_eq!(
            parse_hover(hover),
            Some((
                "const ItElementType &".to_string(),
                Some("const TTuple<int, TFunction<void ()>> &".to_string())
            ))
        );
        assert_eq!(
            parse_hover("Type: void (*)()"),
            Some(("void (*)()".to_string(), None))
        );
        assert_eq!(
            container_of_iterator("It = this->Map.CreateIterator(); It;"),
            Some((11, false))
        );
        assert_eq!(
            container_of_iterator("It = Map->CreateConstIterator(); It;"),
            Some((5, true))
        );
        assert_eq!(container_of_iterator("It = Get().CreateIterator();"), None);
    }
}
