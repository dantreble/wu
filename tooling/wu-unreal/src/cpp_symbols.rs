//! Finds the reflected C++ class, function or property at a position, and how
//! the project's classes inherit from each other. It reads declarations only as
//! far as Unreal's own header tool requires them to be regular.

use crate::asset::short_name;
use crate::files;
use crate::specifiers::Macro;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;

/// What to look for in Blueprints. Names have no `A`, `U`, `F` or `I` prefix,
/// as in assets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Symbol {
    Type(String),
    Member {
        name: String,
        /// Classes that declare a member of this name.
        owners: Vec<String>,
    },
}

#[derive(Debug)]
struct Declaration {
    /// As written, such as `ADoor`.
    name: String,
    name_range: Range<usize>,
    /// `None` for the `IInterface` half of an interface.
    macro_range: Option<Range<usize>>,
    bases: Vec<String>,
    body: Range<usize>,
    members: Vec<MemberDeclaration>,
}

#[derive(Debug)]
struct MemberDeclaration {
    name: String,
    name_range: Range<usize>,
    macro_range: Range<usize>,
}

#[derive(Default)]
struct Type {
    bases: Vec<String>,
    members: HashSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inherits {
    Yes,
    No,
    /// The bases lead out of the project, into classes that were not read.
    Unknown,
}

/// The reflected types of a project, by name without prefix.
#[derive(Default)]
pub struct Types(HashMap<String, Type>);

impl Types {
    pub fn scan(project_dir: &Path) -> Self {
        let mut headers = Vec::new();
        for folder in ["Source", "Plugins"] {
            files::collect(&project_dir.join(folder), &["h"], &mut headers);
        }
        let mut types = Self::default();
        for declarations in files::parallel_map(&headers, |path| match std::fs::read(path) {
            Ok(bytes) => declarations(&String::from_utf8_lossy(&bytes)),
            Err(error) => {
                eprintln!("wu-unreal: reading {}: {error}", path.display());
                Vec::new()
            }
        }) {
            types.extend(declarations);
        }
        types
    }

    pub fn add(&mut self, text: &str) {
        self.extend(declarations(text));
    }

    fn extend(&mut self, declarations: Vec<Declaration>) {
        for declaration in declarations {
            // Both halves of an interface share a name in assets.
            let entry = self
                .0
                .entry(unprefixed(&declaration.name).to_string())
                .or_default();
            entry.bases.extend(
                declaration
                    .bases
                    .iter()
                    .map(|base| unprefixed(base).to_string()),
            );
            entry
                .members
                .extend(declaration.members.into_iter().map(|member| member.name));
        }
    }

    pub fn contains(&self, class: &str) -> bool {
        self.0.contains_key(class)
    }

    /// Whether `class` is `ancestor` or inherits from it.
    pub fn inherits(&self, class: &str, ancestor: &str) -> Inherits {
        let mut visited = HashSet::new();
        let mut pending = vec![class];
        let mut left_project = false;
        while let Some(class) = pending.pop() {
            if class == ancestor {
                return Inherits::Yes;
            }
            if !visited.insert(class) {
                continue;
            }
            match self.0.get(class) {
                Some(declared) => pending.extend(declared.bases.iter().map(String::as_str)),
                None => left_project = true,
            }
        }
        // The engine never inherits from the project.
        if left_project && !self.contains(ancestor) {
            Inherits::Unknown
        } else {
            Inherits::No
        }
    }

    fn owners(&self, member: &str, visible_from: Option<&str>) -> Vec<String> {
        let mut owners: Vec<String> = self
            .0
            .iter()
            .filter(|(class, declared)| {
                declared.members.contains(member)
                    && visible_from.is_none_or(|from| self.inherits(from, class) == Inherits::Yes)
            })
            .map(|(class, _)| class.clone())
            .collect();
        owners.sort();
        owners
    }
}

/// `types` must include the declarations in `text`.
pub fn symbol_at(text: &str, offset: usize, types: &Types) -> Option<Symbol> {
    let tokens = tokenize(text);
    let position = tokens
        .iter()
        .position(|token| token.is_word() && token.range.contains(&offset))
        .or_else(|| {
            // The cursor may sit just after the word.
            tokens
                .iter()
                .position(|token| token.is_word() && token.range.end == offset)
        })?;
    let token = &tokens[position];
    let declarations = parse(&tokens);

    for declaration in &declarations {
        let class = unprefixed(&declaration.name);
        if declaration.name_range == token.range
            || declaration.macro_range.as_ref() == Some(&token.range)
        {
            return Some(Symbol::Type(class.to_string()));
        }
        for member in &declaration.members {
            if member.name_range == token.range || member.macro_range == token.range {
                return Some(Symbol::Member {
                    name: member.name.clone(),
                    owners: vec![class.to_string()],
                });
            }
        }
    }

    let previous = position
        .checked_sub(1)
        .and_then(|index| tokens.get(index))
        .map(|token| token.text);
    let qualifier = position
        .checked_sub(2)
        .and_then(|index| tokens.get(index))
        .filter(|token| previous == Some("::") && token.is_word())
        .map(|token| unprefixed(token.text));
    if qualifier.is_none()
        && !matches!(previous, Some("." | "->"))
        && has_type_prefix(token.text)
        && types.contains(unprefixed(token.text))
    {
        return Some(Symbol::Type(unprefixed(token.text).to_string()));
    }

    // Unreal generates calls to these from the declared function.
    let name = ["_Implementation", "_Validate"]
        .iter()
        .find_map(|suffix| token.text.strip_suffix(suffix))
        .unwrap_or(token.text);
    let visible_from = match previous {
        // The type of the object is not known here.
        Some("." | "->") => None,
        Some("::") => match qualifier? {
            "Super" | "ThisClass" => Some(enclosing_class(&tokens, position, &declarations)?),
            qualifier => Some(qualifier),
        },
        // An unqualified name is a member of the class around it, or a local.
        _ => Some(enclosing_class(&tokens, position, &declarations)?),
    };
    let owners = types.owners(name, visible_from);
    (!owners.is_empty()).then(|| Symbol::Member {
        name: name.to_string(),
        owners,
    })
}

/// The class or struct, without prefix, that declares the `UPROPERTY` called
/// `name` on one of the lines.
pub fn class_of_property(text: &str, name: &str, rows: &[usize]) -> Option<String> {
    let is_on_row = |offset: usize| {
        let row = text[..offset].bytes().filter(|byte| *byte == b'\n').count();
        rows.contains(&row)
    };
    let declaration = declarations(text).into_iter().find(|declaration| {
        declaration.members.iter().any(|member| {
            member.name == name
                && &text[member.macro_range.clone()] == "UPROPERTY"
                && is_on_row(member.name_range.start)
        })
    })?;
    Some(unprefixed(&declaration.name).to_string())
}

/// The class whose body, or whose member function's body, the token is in.
fn enclosing_class<'a>(
    tokens: &[Token<'a>],
    position: usize,
    declarations: &'a [Declaration],
) -> Option<&'a str> {
    let offset = tokens.get(position)?.range.start;
    if let Some(declaration) = declarations
        .iter()
        .find(|declaration| declaration.body.contains(&offset))
    {
        return Some(unprefixed(&declaration.name));
    }
    let mut depth = 0usize;
    let mut class = None;
    for window in tokens.get(..position)?.windows(4) {
        match window[0].text {
            "{" => depth += 1,
            "}" => depth = depth.saturating_sub(1),
            _ => {}
        }
        // Namespaces are rare around member functions but do occur.
        if depth <= 1
            && window[0].is_word()
            && has_type_prefix(window[0].text)
            && window[1].text == "::"
            && (window[2].text == "~" || window[3].text == "(")
        {
            class = Some(unprefixed(window[0].text));
        }
    }
    class
}

fn has_type_prefix(name: &str) -> bool {
    let mut characters = name.chars();
    matches!(characters.next(), Some('A' | 'U' | 'F' | 'I' | 'E'))
        && characters.next().is_some_and(|c| c.is_ascii_uppercase())
}

/// Drops the prefix that Unreal requires in C++ but leaves out of assets.
/// Enums keep their `E`.
fn unprefixed(name: &str) -> &str {
    let name = short_name(name);
    if has_type_prefix(name) && !name.starts_with('E') {
        &name[1..]
    } else {
        name
    }
}

#[derive(Clone, Debug)]
struct Token<'a> {
    text: &'a str,
    range: Range<usize>,
}

impl Token<'_> {
    fn is_word(&self) -> bool {
        self.text
            .starts_with(|c: char| c.is_alphabetic() || c == '_')
    }
}

/// Splits code into words and punctuation, without comments, literals and
/// preprocessor lines.
fn tokenize(text: &str) -> Vec<Token<'_>> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    let mut line_start = true;
    while let Some(&byte) = bytes.get(index) {
        let rest = &bytes[index..];
        let start = index;
        if byte == b'\n' {
            line_start = true;
            index += 1;
        } else if byte.is_ascii_whitespace() {
            index += 1;
        } else if rest.starts_with(b"//") {
            index += line_length(rest);
        } else if rest.starts_with(b"/*") {
            index += rest
                .windows(2)
                .skip(2)
                .position(|pair| pair == b"*/")
                .map_or(rest.len(), |length| length + 4);
        } else if byte == b'#' && line_start {
            index += line_length(rest);
        } else if byte == b'"' || byte == b'\'' {
            line_start = false;
            index += 1;
            while let Some(&current) = bytes.get(index) {
                index += if current == b'\\' { 2 } else { 1 };
                if current == byte || current == b'\n' {
                    break;
                }
            }
        } else if is_word_byte(byte) {
            line_start = false;
            while bytes.get(index).copied().is_some_and(is_word_byte) {
                index += 1;
            }
            // `1'000` would otherwise open a character literal.
            while byte.is_ascii_digit()
                && bytes.get(index) == Some(&b'\'')
                && bytes.get(index + 1).copied().is_some_and(is_word_byte)
            {
                index += 1;
                while bytes.get(index).copied().is_some_and(is_word_byte) {
                    index += 1;
                }
            }
            tokens.push(Token {
                text: &text[start..index],
                range: start..index,
            });
        } else {
            line_start = false;
            index += if rest.starts_with(b"::") || rest.starts_with(b"->") {
                2
            } else {
                1
            };
            tokens.push(Token {
                text: &text[start..index],
                range: start..index,
            });
        }
    }
    tokens
}

/// Bytes past ASCII belong to a character that cannot be punctuation in code.
fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

/// Up to the end of the line, following trailing backslashes.
fn line_length(bytes: &[u8]) -> usize {
    let mut index = 0;
    while let Some(length) = bytes[index..].iter().position(|byte| *byte == b'\n') {
        let line = bytes[index..index + length].trim_ascii_end();
        index += length;
        if !line.ends_with(b"\\") {
            return index;
        }
        index += 1;
    }
    bytes.len()
}

fn declarations(text: &str) -> Vec<Declaration> {
    // Most of the engine's and plugins' other headers have nothing reflected.
    if !text.contains("GENERATED_") && !text.contains("UENUM") {
        return Vec::new();
    }
    parse(&tokenize(text))
}

fn parse(tokens: &[Token]) -> Vec<Declaration> {
    let mut declarations: Vec<Declaration> = Vec::new();
    let mut index = 0;
    let mut reflected = None;
    while let Some(token) = tokens.get(index) {
        match token.text {
            "UCLASS" | "USTRUCT" | "UINTERFACE" | "UENUM" if next_is(tokens, index, "(") => {
                reflected = Some(token.range.clone());
                index = skip_group(tokens, index + 1);
            }
            "UPROPERTY" | "UFUNCTION" if next_is(tokens, index, "(") => {
                let end = skip_group(tokens, index + 1);
                let member = match Macro::from_name(token.text) {
                    Some(Macro::Function) => function_name(tokens, end),
                    _ => property_name(tokens, end),
                };
                if let Some(name) = member.and_then(|index| tokens.get(index))
                    && let Some(declaration) = declarations
                        .iter_mut()
                        .rev()
                        .find(|declaration| declaration.body.contains(&token.range.start))
                {
                    declaration.members.push(MemberDeclaration {
                        name: name.text.to_string(),
                        name_range: name.range.clone(),
                        macro_range: token.range.clone(),
                    });
                }
                index = end;
            }
            "class" | "struct" | "enum" => {
                let is_enum = token.text == "enum";
                if is_enum
                    && tokens
                        .get(index + 1)
                        .is_some_and(|next| next.text == "class")
                {
                    index += 1;
                }
                if let Some(declaration) = parse_type(tokens, index + 1, is_enum, &reflected) {
                    declarations.push(declaration);
                    reflected = None;
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    declarations
}

fn parse_type(
    tokens: &[Token],
    start: usize,
    is_enum: bool,
    macro_range: &Option<Range<usize>>,
) -> Option<Declaration> {
    let mut index = start;
    let mut name: Option<&Token> = None;
    let mut bases = Vec::new();
    loop {
        let token = tokens.get(index)?;
        match token.text {
            "{" => break,
            ":" => {
                while !next_is(tokens, index, "{") {
                    index += 1;
                    let base = tokens.get(index)?;
                    match base.text {
                        "<" => index = skip_angles(tokens, index)?,
                        ";" | "(" => return None,
                        "public" | "protected" | "private" | "virtual" => {}
                        _ if base.is_word() && !is_enum => {
                            // Only the last part of `Namespace::Base` counts.
                            if tokens
                                .get(index - 1)
                                .is_some_and(|token| token.text == "::")
                            {
                                bases.pop();
                            }
                            bases.push(base.text.to_string());
                        }
                        _ => {}
                    }
                }
            }
            // `alignas(16)` or `UE_DEPRECATED(5.1, "")` before the name.
            "(" if name.is_some() => {
                index = skip_group(tokens, index);
                name = None;
                continue;
            }
            "final" => {}
            _ if token.is_word() => name = Some(token),
            _ => return None,
        }
        index += 1;
    }
    let name = name?;
    if macro_range.is_none() && !(name.text.starts_with('I') && has_type_prefix(name.text)) {
        return None;
    }
    let end = skip_group(tokens, index);
    let body_end = tokens
        .get(end)
        .or(tokens.last())
        .map_or(token_end(tokens, index), |token| token.range.start);
    Some(Declaration {
        name: name.text.to_string(),
        name_range: name.range.clone(),
        macro_range: macro_range.clone(),
        bases,
        body: tokens.get(index)?.range.start..body_end,
        members: Vec::new(),
    })
}

fn token_end(tokens: &[Token], index: usize) -> usize {
    tokens.get(index).map_or(0, |token| token.range.end)
}

fn next_is(tokens: &[Token], index: usize, text: &str) -> bool {
    tokens.get(index + 1).is_some_and(|next| next.text == text)
}

/// Index after the bracket that closes the one at `open`.
fn skip_group(tokens: &[Token], open: usize) -> usize {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.text {
            "(" | "{" | "[" => depth += 1,
            ")" | "}" | "]" => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return index + 1;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// Index of the `>` that closes the `<` at `open`.
fn skip_angles(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.text {
            "<" => depth += 1,
            ">" => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            ";" | "{" => return None,
            _ => {}
        }
    }
    None
}

fn function_name(tokens: &[Token], start: usize) -> Option<usize> {
    let mut index = start;
    let mut name = None;
    loop {
        let token = tokens.get(index)?;
        match token.text {
            "(" if name.is_some_and(|name: usize| is_attribute(tokens[name].text)) => {
                index = skip_group(tokens, index);
                name = None;
                continue;
            }
            "(" => return name,
            "<" => index = skip_angles(tokens, index)?,
            ";" | "{" | "}" => return None,
            _ if token.is_word() => name = Some(index),
            _ => {}
        }
        index += 1;
    }
}

fn property_name(tokens: &[Token], start: usize) -> Option<usize> {
    let mut index = start;
    let mut name = None;
    loop {
        let token = tokens.get(index)?;
        match token.text {
            "(" => {
                index = skip_group(tokens, index);
                name = None;
                continue;
            }
            "<" => index = skip_angles(tokens, index)?,
            ";" | "=" | "[" | "{" | ":" => return name,
            "}" => return None,
            _ if token.is_word() => name = Some(index),
            _ => {}
        }
        index += 1;
    }
}

fn is_attribute(name: &str) -> bool {
    name == "alignas" || name == "__declspec" || name.starts_with("UE_DEPRECATED")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOOR: &str = r#"
#define UPROPERTY_LIKE(x) \
    class UNotReal { UPROPERTY() int32 Nope; };
/* UCLASS() class UCommented {}; */
class UForward;
UENUM(BlueprintType)
enum class EDoorState : uint8 { Open UMETA(DisplayName = "Open)"), Closed };

UINTERFACE(MinimalAPI)
class UOpenable : public UInterface { GENERATED_BODY() };
class GAME_API IOpenable
{
    GENERATED_BODY()
public:
    UFUNCTION(BlueprintNativeEvent)
    bool Open(AActor* Opener);
};

UCLASS(Abstract, meta = (DisplayName = "Door {"))
class UE_DEPRECATED(5.1, "old") GAME_API ADoor final : public Base::AMyActor, public IOpenable, private TMixin<ADoor, int>
{
    GENERATED_BODY()
public:
    UPROPERTY(EditAnywhere, meta = (ClampMin = 0))
    TMap<FName, TObjectPtr<UObject>> Hinges = {};
    UPROPERTY() uint8 bLocked : 1;
    UE_DEPRECATED(5.1, "x") UPROPERTY() float Speed{1'000.f};
    UFUNCTION(BlueprintCallable)
    virtual TArray<FHitResult> Slam(float Force = 1.0f) const;
    UFUNCTION() UE_DEPRECATED(5.2, "y") static void Knock();
    virtual bool Open_Implementation(AActor* Opener) override;
    struct FInner { int32 Speed; };
};
"#;

    fn types(texts: &[&str]) -> Types {
        let mut types = Types::default();
        for text in texts {
            types.add(text);
        }
        types
    }

    /// The cursor is at `|` in the last text.
    fn symbol(texts: &[&str]) -> Option<Symbol> {
        let marked = texts.last().unwrap();
        let offset = marked.find('|').unwrap();
        let text = marked.replacen('|', "", 1);
        let mut types = types(&texts[..texts.len() - 1]);
        types.add(&text);
        symbol_at(&text, offset, &types)
    }

    fn at(before: &str, after: &str) -> Option<Symbol> {
        let text = format!("{before}{after}");
        assert_eq!(DOOR.matches(&text).count(), 1, "{text}");
        symbol(&[&DOOR.replacen(&text, &format!("{before}|{after}"), 1)])
    }

    fn member(name: &str, owners: &[&str]) -> Option<Symbol> {
        Some(Symbol::Member {
            name: name.into(),
            owners: owners.iter().map(|owner| owner.to_string()).collect(),
        })
    }

    #[test]
    fn finds_declarations() {
        let door = Some(Symbol::Type("Door".into()));
        assert_eq!(at("GAME_API AD", "oor"), door);
        assert_eq!(at("UCL", "ASS(Abstract"), door);
        assert_eq!(
            at("class EDoor", "State"),
            Some(Symbol::Type("EDoorState".into()))
        );
        assert_eq!(
            at("class UOpen", "able"),
            Some(Symbol::Type("Openable".into()))
        );
        assert_eq!(at(">> Hin", "ges"), member("Hinges", &["Door"]));
        assert_eq!(at("uint8 bLocked", " : 1"), member("bLocked", &["Door"]));
        assert_eq!(at("float Sp", "eed{"), member("Speed", &["Door"]));
        assert_eq!(at("FHitResult> S", "lam("), member("Slam", &["Door"]));
        assert_eq!(at("static void K", "nock"), member("Knock", &["Door"]));
        assert_eq!(
            at("UFUNC", "TION(BlueprintCallable"),
            member("Slam", &["Door"])
        );
        assert_eq!(at("bool Op", "en(AActor"), member("Open", &["Openable"]));
        assert_eq!(
            at("bool Open_Impl", "ementation"),
            member("Open", &["Openable"])
        );
        assert_eq!(at("float For", "ce"), None);
    }

    #[test]
    fn resolves_uses_by_class() {
        const WINDOW: &str = "UCLASS() class AWindow : public AActor { GENERATED_BODY()\n\
            UPROPERTY() float Speed; };";
        let source = |code: &str| symbol(&[DOOR, WINDOW, code]);
        assert_eq!(
            source("void ADoor::Slam(float Force) { S|peed = 2; }"),
            member("Speed", &["Door"])
        );
        assert_eq!(
            source("void ADoor::A() { } void AWindow::Tick(float T) { S|peed = 2; }"),
            member("Speed", &["Window"])
        );
        assert_eq!(
            source("void Free() { Door->S|peed = 2; }"),
            member("Speed", &["Door", "Window"])
        );
        assert_eq!(
            source("bool ADoor::Op|en_Implementation(AActor* Opener) {}"),
            member("Open", &["Openable"])
        );
        assert_eq!(
            source("void F() { A|Door* Door; }"),
            Some(Symbol::Type("Door".into()))
        );
        assert_eq!(source("void F() { float S|peed; }"), None);
        assert_eq!(source("void ADoor::F() { \"S|peed\"; }"), None);
    }

    #[test]
    fn follows_bases_out_of_the_project() {
        let types = types(&[
            DOOR,
            "UCLASS() class AVault : public ADoor { GENERATED_BODY() };",
        ]);
        assert_eq!(types.inherits("Vault", "Door"), Inherits::Yes);
        assert_eq!(types.inherits("Vault", "Openable"), Inherits::Yes);
        assert_eq!(types.inherits("Vault", "MyActor"), Inherits::Yes);
        assert_eq!(types.inherits("Vault", "Pawn"), Inherits::Unknown);
        assert_eq!(types.inherits("Door", "Vault"), Inherits::No);
        assert_eq!(types.inherits("Pawn", "Door"), Inherits::No);
        assert!(!types.contains("Commented") && !types.contains("NotReal"));
        assert!(!types.contains("Inner"));
    }

    #[test]
    fn survives_incomplete_code() {
        for end in (0..DOOR.len()).filter(|end| DOOR.is_char_boundary(*end)) {
            let text = &DOOR[..end];
            symbol_at(text, end / 2, &types(&[text]));
        }
    }
}
