//! Works out which indexed symbol a name in a file refers to, by inferring the
//! types of the expressions around it. It has no preprocessor or overload
//! resolution, so it says when it is unsure rather than guess.

use super::scanner::{
    Body, DEFINITION, FileSymbols, SPECIALIZATION, Symbol, SymbolKind, Token, TokenKind, column_at,
    is_keyword, is_macro_name, matching_angle, matching_angle_backwards, matching_bracket,
    matching_bracket_backwards, scan, split_arguments, tokenize, type_text,
};
use super::shaders::Scope;
use super::{CodeIndex, Found, file_key};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// Types whose `->` reaches the object named by their first argument.
const POINTER_TYPES: &[&str] = &[
    "TObjectPtr",
    "TSharedPtr",
    "TSharedRef",
    "TWeakPtr",
    "TWeakObjectPtr",
    "TStrongObjectPtr",
    "TUniquePtr",
    "TScriptInterface",
    "TOptional",
    "TNonNullPtr",
    "TNotNull",
    "TRefCountPtr",
    "TPimplPtr",
    "TLazyObjectPtr",
    "TSoftObjectPtr",
    "TAutoPtr",
    "TValueOrError",
    "TGCObjectScopeGuard",
];
/// Their methods that return that object.
const POINTER_GETTERS: &[&str] = &[
    "Get",
    "Pin",
    "GetValue",
    "GetEvenIfUnreachable",
    "LoadSynchronous",
    "ToSharedRef",
    "ToSharedPtr",
    "GetInterface",
];
const DEPTH_LIMIT: usize = 12;

pub struct Document {
    pub path: Arc<str>,
    pub source: Vec<u8>,
    tokens: Vec<Token>,
    /// Tokens of preprocessor lines. Their indexes follow those of `tokens`.
    directives: Vec<Token>,
    symbols: FileSymbols,
    is_shader: bool,
}

impl Document {
    /// A document that is read as `text`, which has the same length as `source`.
    /// `attributes` are tokens that only `source` has.
    pub(super) fn shader_read_as(
        path: Arc<str>,
        source: Vec<u8>,
        text: &[u8],
        attributes: Vec<Token>,
    ) -> Self {
        let (tokens, mut directives) = tokenize(text);
        // Both stand outside statements, and can only name globals.
        directives.extend(attributes);
        directives.sort_by_key(|token| token.start);
        Self {
            path,
            source,
            tokens,
            directives,
            symbols: scan(text),
            is_shader: true,
        }
    }

    pub fn new(path: Arc<str>, source: Vec<u8>) -> Self {
        let (tokens, directives) = tokenize(&source);
        let symbols = scan(&source);
        Self {
            is_shader: false,
            path,
            source,
            tokens,
            directives,
            symbols,
        }
    }

    pub fn token(&self, index: usize) -> Option<&Token> {
        match index.checked_sub(self.tokens.len()) {
            None => self.tokens.get(index),
            Some(index) => self.directives.get(index),
        }
    }

    /// The tokens of preprocessor lines, without their `#`.
    pub fn directives(&self) -> &[Token] {
        &self.directives
    }

    pub fn is_directive(&self, index: usize) -> bool {
        index >= self.tokens.len()
    }

    fn text(&self, index: usize) -> &str {
        self.token(index)
            .map_or("", |token| token.text(&self.source))
    }

    fn is(&self, index: usize, byte: u8) -> bool {
        self.tokens.get(index).is_some_and(|token| token.is(byte))
    }

    pub fn name(&self, index: usize) -> &str {
        self.text(index)
    }

    pub fn location(&self, index: usize) -> Option<super::Reference> {
        super::reference(self, index, true)
    }

    /// The name at an offset, or just before it.
    pub fn token_at(&self, offset: usize) -> Option<usize> {
        let find = |tokens: &[Token]| {
            let index = tokens.partition_point(|token| token.end < offset);
            [index, index + 1].into_iter().find(|index| {
                tokens.get(*index).is_some_and(|token| {
                    token.is_identifier() && token.start <= offset && offset <= token.end
                })
            })
        };
        find(&self.tokens).or_else(|| find(&self.directives).map(|index| index + self.tokens.len()))
    }

    /// The `View` in `View.ViewToClip`, from the name after it.
    pub fn object_of(&self, index: usize) -> Option<usize> {
        let object = index.checked_sub(2).filter(|_| !self.is_directive(index))?;
        (self.is(index - 1, b'.') && self.tokens.get(object)?.is_identifier()).then_some(object)
    }

    /// Whether this names a parameter of a function that is only declared here, so
    /// that nothing else refers to it.
    pub fn is_declared_parameter(&self, index: usize) -> bool {
        let Some(token) = self.tokens.get(index).filter(|token| token.is_identifier()) else {
            return false;
        };
        let has_type_before = index.checked_sub(1).is_some_and(|before| {
            let before = &self.tokens[before];
            let text = before.text(&self.source);
            before.is(b'*')
                || before.is(b'&')
                || before.is(b'>')
                || text == "&&"
                || before.is_identifier()
                    && !matches!(
                        text,
                        "const" | "class" | "struct" | "enum" | "typename" | "volatile"
                    )
        });
        let ends = [b',', b')', b'=', b'[']
            .iter()
            .any(|byte| self.is(index + 1, *byte));
        if !has_type_before || !ends || self.body_at(token.start).is_some() {
            return false;
        }
        let mut before = index;
        let mut is_first = true;
        while let Some(previous) = before.checked_sub(1) {
            before = previous;
            match self.tokens[before].kind {
                TokenKind::Punctuation(b')' | b']' | b'}') => {
                    let Some(open) = matching_bracket_backwards(&self.tokens, before) else {
                        return false;
                    };
                    before = open;
                }
                TokenKind::Punctuation(b',') => is_first = false,
                // In a default value, rather than a name.
                TokenKind::Punctuation(b'=') if is_first => return false,
                TokenKind::Punctuation(b'(') => {
                    return before.checked_sub(1).is_some_and(|function| {
                        self.tokens[function].is_identifier()
                            && !is_macro_name(self.text(function))
                            && !is_keyword(self.text(function).as_bytes())
                    });
                }
                TokenKind::Punctuation(b';' | b'{' | b'[') => return false,
                _ => {}
            }
        }
        false
    }

    fn body_at(&self, offset: usize) -> Option<&Body> {
        self.symbols
            .bodies
            .iter()
            .filter(|body| body.start <= offset && offset < body.end)
            .min_by_key(|body| body.end - body.start)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
struct TypeRef {
    name: String,
    arguments: Vec<String>,
    /// The class or namespace whose code names it, when that is not the code
    /// being looked at.
    scope: String,
}

impl TypeRef {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() || matches!(text, "auto" | "void") {
            return None;
        }
        let Some(open) = text.find('<') else {
            return Some(Self {
                name: text.trim_start_matches("::").to_string(),
                ..Self::default()
            });
        };
        let (arguments, rest) = split_template(&text[open..]);
        // `TArray<T>::ElementType`
        let name = format!("{}{rest}", &text[..open]);
        Some(Self {
            name: name.trim_start_matches("::").to_string(),
            arguments,
            scope: String::new(),
        })
    }

    fn in_scope(mut self, scope: &str) -> Self {
        self.scope = scope.to_string();
        self
    }

    fn short_name(&self) -> &str {
        short_name(&self.name)
    }

    fn pointee(&self) -> Option<Self> {
        if POINTER_TYPES.contains(&self.short_name()) {
            self.argument(0)
        } else {
            None
        }
    }

    fn argument(&self, index: usize) -> Option<Self> {
        Some(Self::parse(self.arguments.get(index)?)?.in_scope(&self.scope))
    }
}

/// Splits `<A,B<C>>rest` into its arguments and what follows.
fn split_template(text: &str) -> (Vec<String>, &str) {
    let mut arguments = Vec::new();
    let mut depth = 0;
    let mut start = 1;
    if !text.starts_with('<') {
        return (arguments, text);
    }
    for (index, character) in text.char_indices() {
        match character {
            '<' => depth += 1,
            ',' if depth == 1 => {
                arguments.push(text[start..index].to_string());
                start = index + 1;
            }
            '>' => {
                depth -= 1;
                if depth == 0 {
                    arguments.push(text[start..index].to_string());
                    return (arguments, &text[index + 1..]);
                }
            }
            _ => {}
        }
    }
    (Vec::new(), "")
}

fn split_bases(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    split_template(&format!("<{text}>")).0
}

fn short_name(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

fn join(container: &str, name: &str) -> String {
    if container.is_empty() {
        name.to_string()
    } else {
        format!("{container}::{name}")
    }
}

/// Whether `container` is `path`, or `path` inside further namespaces.
fn path_matches(container: &str, path: &str) -> bool {
    container
        .strip_suffix(path)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with("::"))
}

fn substitute(text: &str, parameters: &[String], arguments: &[String]) -> String {
    if parameters.is_empty() || arguments.is_empty() {
        return text.to_string();
    }
    let mut result = String::new();
    let mut word = String::new();
    for character in text.chars().chain(std::iter::once('\0')) {
        if character.is_alphanumeric() || character == '_' {
            word.push(character);
            continue;
        }
        match parameters
            .iter()
            .position(|parameter| *parameter == word)
            .and_then(|index| arguments.get(index))
        {
            Some(argument) => result.push_str(argument),
            None => result.push_str(&word),
        }
        word.clear();
        if character != '\0' {
            result.push(character);
        }
    }
    result
}

struct Record {
    full_name: String,
    found: Found,
    parameters: Vec<String>,
    arguments: Vec<String>,
}

impl Record {
    fn bases(&self) -> Vec<String> {
        split_bases(split_template(&self.found.symbol.type_name).1)
            .iter()
            .map(|base| substitute(base, &self.parameters, &self.arguments))
            .collect()
    }
}

struct Member {
    found: Found,
    /// The class it was found in, with the arguments used there.
    parameters: Vec<String>,
    arguments: Vec<String>,
}

/// What a name refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Index of the token that declares a local variable or parameter.
    Local(usize),
    /// Overloads, and the declaration and definition of each.
    Symbols(Vec<Found>),
}

/// Where a type is declared, seen from some place in a file.
#[derive(Debug, PartialEq, Eq)]
pub enum TypeScope {
    Visible,
    /// Only usable with this namespace or class before it.
    Inside(String),
    Unclear,
}

pub struct Resolver<'a> {
    index: &'a CodeIndex,
    scope: Option<Scope<'a>>,
    names: RefCell<HashMap<String, Rc<Vec<Found>>>>,
    related: RefCell<HashMap<(String, String), bool>>,
}

impl<'a> Resolver<'a> {
    pub fn new(index: &'a CodeIndex) -> Self {
        Self {
            index,
            scope: None,
            names: RefCell::default(),
            related: RefCell::default(),
        }
    }

    pub(super) fn for_shader(index: &'a CodeIndex, scope: Scope<'a>) -> Self {
        Self {
            scope: Some(scope),
            ..Self::new(index)
        }
    }

    fn symbols_named(&self, name: &str) -> Rc<Vec<Found>> {
        if let Some(found) = self.names.borrow().get(name) {
            return found.clone();
        }
        let found = self.index.symbols_named(name);
        let found = Rc::new(match &self.scope {
            Some(scope) => scope.narrow(found),
            None => found,
        });
        self.names
            .borrow_mut()
            .insert(name.to_string(), found.clone());
        found
    }

    /// Finds the class a type names, looking through aliases.
    fn record(&self, type_ref: &TypeRef, from: &str, depth: usize) -> Option<Record> {
        if depth > DEPTH_LIMIT {
            return None;
        }
        let from = if type_ref.scope.is_empty() {
            from
        } else {
            &type_ref.scope
        };
        let short = type_ref.short_name();
        let candidates = self.symbols_named(short);
        let qualifier = type_ref.name.strip_suffix(short).unwrap_or("");
        let qualifier = qualifier.trim_end_matches("::");
        let best = candidates
            .iter()
            .filter(|found| {
                found.symbol.kind.is_type()
                    || (found.symbol.kind == SymbolKind::Macro
                        && !found.symbol.type_name.is_empty())
            })
            .filter(|found| {
                qualifier.is_empty() || path_matches(&found.symbol.container, qualifier)
            })
            .max_by_key(|found| {
                let container = &found.symbol.container;
                let is_visible = container.is_empty()
                    || from == container
                    || from
                        .strip_prefix(container.as_str())
                        .is_some_and(|rest| rest.starts_with("::"));
                (
                    // The innermost enclosing scope that has it.
                    if is_visible { container.len() + 1 } else { 0 },
                    found.symbol.flags & SPECIALIZATION == 0,
                    found.symbol.kind.is_record(),
                    !found.symbol.type_name.is_empty(),
                )
            })?;
        let symbol = &best.symbol;
        if matches!(symbol.kind, SymbolKind::Alias | SymbolKind::Macro) {
            let (parameters, target) = split_template(&symbol.type_name);
            let target = substitute(target, &parameters, &type_ref.arguments);
            let target = TypeRef::parse(&target)?;
            if target.name == type_ref.name && symbol.container.is_empty() {
                return None;
            }
            return self.record(&target, &symbol.container, depth + 1);
        }
        let (mut parameters, _) = split_template(&symbol.type_name);
        if parameters.is_empty() && !type_ref.arguments.is_empty() {
            // `TList<int32>::FElement` uses the parameters of the class around it.
            let outer = self
                .symbols_named(short_name(&symbol.container))
                .iter()
                .find(|outer| {
                    outer.symbol.kind.is_record()
                        && outer.symbol.flags & SPECIALIZATION == 0
                        && join(&outer.symbol.container, &outer.symbol.name) == symbol.container
                })
                .cloned();
            if let Some(outer) = outer {
                parameters = split_template(&outer.symbol.type_name).0;
            }
        }
        Some(Record {
            full_name: join(&symbol.container, &symbol.name),
            parameters,
            arguments: type_ref.arguments.clone(),
            found: best.clone(),
        })
    }

    /// Finds a member in a class or the nearest base that has it.
    fn members(&self, type_ref: &TypeRef, name: &str, from: &str, depth: usize) -> Vec<Member> {
        let Some(record) = self.record(type_ref, from, 0) else {
            return Vec::new();
        };
        if name == record.found.symbol.name && record.found.symbol.kind.is_record() {
            // A class's name inside it is the class, not its constructor.
            return vec![Member {
                found: record.found,
                parameters: Vec::new(),
                arguments: Vec::new(),
            }];
        }
        let is_enum = record.found.symbol.kind == SymbolKind::Enum;
        let own: Vec<Member> = self
            .symbols_named(name)
            .iter()
            .filter(|found| {
                found.symbol.container == record.full_name
                    // The value of a plain `enum`, named through it all the same.
                    || (is_enum
                        && found.symbol.kind == SymbolKind::Enumerator
                        && found.symbol.type_name == record.found.symbol.name
                        && found.symbol.container == record.found.symbol.container)
                    // `namespace UE { … }` in the header, `UE::FFoo::Bar` in the file.
                    || (found.symbol.kind.is_function()
                        && !found.symbol.container.is_empty()
                        && path_matches(&record.full_name, &found.symbol.container))
            })
            .map(|found| Member {
                found: found.clone(),
                parameters: record.parameters.clone(),
                arguments: record.arguments.clone(),
            })
            .collect();
        if !own.is_empty() || depth > DEPTH_LIMIT {
            return own;
        }
        record
            .bases()
            .iter()
            .filter_map(|base| TypeRef::parse(base))
            .filter(|base| base.name != type_ref.name)
            .map(|base| self.members(&base, name, &record.full_name, depth + 1))
            .find(|members| !members.is_empty())
            .unwrap_or_default()
    }

    /// The type of a field, or the one a function returns.
    fn member_type(&self, member: &Member, call_arguments: &[String]) -> Option<TypeRef> {
        let symbol = &member.found.symbol;
        if symbol.kind.is_type() {
            return Some(TypeRef::parse(&symbol.name)?.in_scope(&symbol.container));
        }
        if symbol.kind == SymbolKind::Enumerator {
            return Some(TypeRef::parse(&symbol.type_name)?.in_scope(&symbol.container));
        }
        let (parameters, text) = split_template(&symbol.type_name);
        let text = substitute(text, &parameters, call_arguments);
        let text = substitute(&text, &member.parameters, &member.arguments);
        let type_ref = TypeRef::parse(&text)?;
        // `ElementType` and other aliases inside the class.
        if type_ref.arguments.is_empty() && !symbol.container.is_empty() {
            let alias = self
                .symbols_named(type_ref.short_name())
                .iter()
                .find(|found| {
                    found.symbol.kind == SymbolKind::Alias
                        && found.symbol.container == symbol.container
                })
                .cloned();
            if let Some(alias) = alias {
                let (_, target) = split_template(&alias.symbol.type_name);
                let target = substitute(target, &member.parameters, &member.arguments);
                return Some(TypeRef::parse(&target)?.in_scope(&symbol.container));
            }
        }
        Some(type_ref.in_scope(&symbol.container))
    }

    /// Whether a new local variable in the function at `offset` would clash with
    /// another or hide a member, which Unreal's builds do not allow.
    pub fn is_name_taken(&self, document: &Document, offset: usize, name: &str) -> bool {
        let Some(body) = document.body_at(offset) else {
            return document
                .tokens
                .iter()
                .any(|token| token.text(&document.source) == name);
        };
        let is_in_body = document.tokens.iter().enumerate().any(|(index, token)| {
            token.start >= body.start
                && token.end <= body.end
                && token.text(&document.source) == name
                && !index.checked_sub(1).is_some_and(|before| {
                    document.is(before, b'.')
                        || matches!(
                            document.tokens[before].kind,
                            TokenKind::Arrow | TokenKind::PathSeparator
                        )
                })
        });
        is_in_body
            || TypeRef::parse(&body.container).is_some_and(|class| {
                self.members(&class, name, "", 0)
                    .iter()
                    .any(|member| member.found.symbol.kind == SymbolKind::Field)
            })
    }

    /// Whether the code at `offset` can name a type without its namespace or class.
    /// `definitions` are the files and lines that clangd names for the type,
    /// if it does.
    pub fn scope_of_type(
        &self,
        document: &Document,
        offset: usize,
        name: &str,
        definitions: &[(String, u32)],
    ) -> TypeScope {
        let found = self.symbols_named(name);
        let types = || found.iter().filter(|found| found.symbol.kind.is_type());
        let is_definition = |found: &&Found| {
            let key = file_key(&found.path);
            definitions
                .iter()
                .any(|(path, line)| *line == found.symbol.line && file_key(path) == key)
        };
        let is_certain = types().any(|found| is_definition(&found));
        let mut containers: Vec<&str> = types()
            .filter(|found| !is_certain || is_definition(found))
            .map(|found| found.symbol.container.as_str())
            .collect();
        containers.sort_unstable();
        containers.dedup();
        let enclosing = document
            .body_at(offset)
            .map_or("", |body| body.container.as_str());
        let is_visible = containers.iter().any(|container| {
            container.is_empty()
                || enclosing == *container
                || enclosing
                    .strip_prefix(container)
                    .is_some_and(|rest| rest.starts_with("::"))
                || !enclosing.is_empty() && self.derives_from(enclosing, container, "", 0)
        });
        match containers.as_slice() {
            _ if is_visible => TypeScope::Visible,
            // The index doesn't know types that macros name, such as `TSet`, and only
            // finds others with the same name.
            [container] if is_certain || self.is_class(container) => {
                if self.is_template(container) {
                    TypeScope::Unclear
                } else {
                    TypeScope::Inside((*container).to_string())
                }
            }
            _ if is_certain => TypeScope::Unclear,
            _ => TypeScope::Visible,
        }
    }

    fn is_class(&self, name: &str) -> bool {
        self.symbols_named(short_name(name)).iter().any(|found| {
            found.symbol.kind.is_record()
                && join(&found.symbol.container, &found.symbol.name) == name
        })
    }

    fn is_template(&self, name: &str) -> bool {
        self.symbols_named(short_name(name)).iter().any(|found| {
            found.symbol.kind.is_record()
                && join(&found.symbol.container, &found.symbol.name) == name
                && found.symbol.type_name.starts_with('<')
        })
    }

    /// Whether one class is, or derives from, the other.
    pub fn is_related(&self, left: &str, right: &str) -> bool {
        if path_matches(left, right) || path_matches(right, left) {
            return true;
        }
        let key = (left.to_string(), right.to_string());
        if let Some(related) = self.related.borrow().get(&key) {
            return *related;
        }
        let related =
            self.derives_from(left, right, "", 0) || self.derives_from(right, left, "", 0);
        self.related.borrow_mut().insert(key, related);
        related
    }

    fn derives_from(&self, class: &str, ancestor: &str, from: &str, depth: usize) -> bool {
        if depth > 2 * DEPTH_LIMIT {
            return false;
        }
        let type_ref = TypeRef {
            name: class.to_string(),
            ..TypeRef::default()
        };
        let Some(record) = self.record(&type_ref, from, 0) else {
            return false;
        };
        record.bases().iter().any(|base| {
            let Some(base) = TypeRef::parse(base) else {
                return false;
            };
            path_matches(ancestor, &base.name)
                || self.derives_from(&base.name, ancestor, &record.full_name, depth + 1)
        })
    }

    pub fn resolve(&self, document: &Document, token: usize) -> Option<Target> {
        Query {
            resolver: self,
            document,
        }
        .target(token, 0)
    }

    /// Where to go from a name: its definition, or its declaration when the
    /// name is the definition.
    pub fn definitions(&self, document: &Document, token: usize) -> Option<Target> {
        let query = Query {
            resolver: self,
            document,
        };
        let Target::Symbols(found) = query.target(token, 0)? else {
            return query.target(token, 0);
        };
        let here = document.token(token)?;
        let is_here = |found: &Found| found.path == document.path && found.symbol.line == here.line;
        let own = found.iter().find(|found| is_here(found)).cloned();
        let mut candidates: Vec<Found> = match &own {
            Some(own) => found
                .iter()
                .filter(|other| {
                    !is_here(other)
                        && other.symbol.max_arguments == own.symbol.max_arguments
                        && (own.symbol.flags & DEFINITION == 0
                            || other.symbol.flags & DEFINITION == 0)
                })
                .cloned()
                .collect(),
            None => query.with_argument_count(found, token),
        };
        if candidates
            .iter()
            .all(|found| found.symbol.kind.is_function() && found.symbol.flags & DEFINITION == 0)
            && own
                .as_ref()
                .is_none_or(|own| own.symbol.flags & DEFINITION == 0)
            && let Some(function) = candidates.first().or(own.as_ref())
        {
            // Unreal's generated code calls this for server and native event functions.
            let implementation = format!("{}_Implementation", function.symbol.name);
            let container = function.symbol.container.clone();
            let found: Vec<Found> = self
                .symbols_named(&implementation)
                .iter()
                .filter(|found| {
                    found.symbol.container == container && found.symbol.flags & DEFINITION != 0
                })
                .cloned()
                .collect();
            if !found.is_empty() {
                candidates = found;
            }
        }
        if own.is_none()
            && candidates
                .iter()
                .any(|found| found.symbol.flags & DEFINITION != 0)
        {
            candidates.retain(|found| found.symbol.flags & DEFINITION != 0);
        }
        if candidates
            .iter()
            .any(|found| found.symbol.flags & SPECIALIZATION == 0)
        {
            candidates.retain(|found| found.symbol.flags & SPECIALIZATION == 0);
        }
        if candidates.is_empty() {
            candidates.extend(own);
        }
        keep_nearest_variant(&mut candidates, &document.path);
        Some(Target::Symbols(candidates))
    }

    /// The body of a function declared at a place another tool found.
    pub fn body_of(&self, name: &str, path: &str, line: u32) -> Option<Found> {
        let found = self.symbols_named(name);
        let destructors = self.symbols_named(&format!("~{name}"));
        let declaration = found.iter().chain(destructors.iter()).find(|found| {
            found.symbol.kind.is_function()
                && found.symbol.line == line
                && *found.path == *path
                && found.symbol.flags & DEFINITION == 0
        })?;
        let has_body = |found: &&Found, name: &str| {
            found.symbol.name == name
                && found.symbol.container == declaration.symbol.container
                && found.symbol.flags & DEFINITION != 0
        };
        let mut bodies: Vec<Found> = found
            .iter()
            .chain(destructors.iter())
            .filter(|found| {
                has_body(found, &declaration.symbol.name)
                    && found.symbol.max_arguments == declaration.symbol.max_arguments
            })
            .cloned()
            .collect();
        if bodies.len() > 1
            && let Some(parameters) = parameter_types(declaration)
        {
            // Overloads with as many parameters.
            let same: Vec<Found> = bodies
                .iter()
                .filter(|body| parameter_types(body).as_ref() == Some(&parameters))
                .cloned()
                .collect();
            if !same.is_empty() {
                bodies = same;
            }
        }
        if bodies.is_empty() {
            let implementation = format!("{name}_Implementation");
            bodies = self
                .symbols_named(&implementation)
                .iter()
                .filter(|found| has_body(found, &implementation))
                .cloned()
                .collect();
        }
        keep_nearest_variant(&mut bodies, path);
        bodies.into_iter().next()
    }

    /// Uses of `target` in a document, as token indexes. The flag is false for
    /// uses that could not be told apart from another symbol's.
    pub fn references(
        &self,
        document: &Document,
        name: &str,
        target: &[Found],
    ) -> Vec<(usize, bool)> {
        let query = Query {
            resolver: self,
            document,
        };
        let is_member = target
            .iter()
            .any(|found| matches!(found.symbol.kind, SymbolKind::Method | SymbolKind::Field));
        let containers: HashSet<&str> = target
            .iter()
            .map(|found| found.symbol.container.as_str())
            .collect();
        document
            .tokens
            .iter()
            .chain(&document.directives)
            .enumerate()
            .filter(|(_, token)| token.is_identifier() && token.text(&document.source) == name)
            .filter_map(|(index, _)| match query.target(index, 0) {
                None => Some((index, false)),
                Some(Target::Local(_)) => None,
                Some(Target::Symbols(found)) => found
                    .iter()
                    .any(|found| {
                        containers.iter().any(|container| {
                            if is_member {
                                matches!(found.symbol.kind, SymbolKind::Method | SymbolKind::Field)
                                    && self.is_related(container, &found.symbol.container)
                            } else {
                                *container == found.symbol.container
                                    || path_matches(container, &found.symbol.container)
                                    || path_matches(&found.symbol.container, container)
                            }
                        })
                    })
                    .then_some((index, true)),
            })
            .collect()
    }

    /// Uses of exactly `target` in a document, as token indexes.
    pub(super) fn uses_of(&self, document: &Document, name: &str, target: &[Found]) -> Vec<usize> {
        let query = Query {
            resolver: self,
            document,
        };
        (0..document.tokens.len() + document.directives.len())
            .filter(|index| {
                document.text(*index) == name
                    && matches!(
                        query.target(*index, 0),
                        Some(Target::Symbols(found))
                            if found.iter().any(|found| target.contains(found))
                    )
            })
            .collect()
    }

    /// The declaration of a local variable, and its uses in the same function.
    pub fn local_references(&self, document: &Document, declaration: usize) -> Vec<usize> {
        let query = Query {
            resolver: self,
            document,
        };
        let name = document.text(declaration);
        (declaration..document.tokens.len())
            .filter(|index| {
                document.text(*index) == name
                    && query.target(*index, 0) == Some(Target::Local(declaration))
            })
            .collect()
    }

    /// Members called `name` in the classes of `target`, and in those they derive
    /// from or that derive from them.
    pub fn related_members(&self, name: &str, target: &[Found]) -> Vec<Found> {
        self.symbols_named(name)
            .iter()
            .filter(|found| {
                matches!(found.symbol.kind, SymbolKind::Method | SymbolKind::Field)
                    && target.iter().any(|target| {
                        self.is_related(&target.symbol.container, &found.symbol.container)
                    })
            })
            .cloned()
            .collect()
    }

    /// Definitions that override a method, and its own.
    pub fn implementations(&self, found: &[Found]) -> Vec<Found> {
        let mut implementations = Vec::new();
        for target in found {
            if target.symbol.kind != SymbolKind::Method {
                continue;
            }
            for other in self.symbols_named(&target.symbol.name).iter() {
                if other.symbol.kind == SymbolKind::Method
                    && other.symbol.flags & DEFINITION != 0
                    && !implementations.contains(other)
                    && (other.symbol.container == target.symbol.container
                        || self.derives_from(
                            &other.symbol.container,
                            &target.symbol.container,
                            "",
                            0,
                        ))
                {
                    implementations.push(other.clone());
                }
            }
        }
        implementations
    }
}

/// The `UPROPERTY` specifiers that name a function.
const PROPERTY_FUNCTIONS: &[&str] = &[
    "ReplicatedUsing",
    "BlueprintGetter",
    "BlueprintSetter",
    "Getter",
    "Setter",
];

/// How a function's parameter types are written, to match a declaration with
/// its definition. Their names may differ.
fn parameter_types(found: &Found) -> Option<Vec<String>> {
    let source = super::read_source(std::path::Path::new(&*found.path)).ok()?;
    let (tokens, _) = tokenize(&source);
    let first = tokens.partition_point(|token| token.line < found.symbol.line);
    let name = (first..tokens.len())
        .take_while(|index| tokens[*index].line == found.symbol.line)
        .find(|index| column_at(&source, tokens[*index].start) == found.symbol.column)?;
    let open = (name..tokens.len().min(name + 8)).find(|index| tokens[*index].is(b'('))?;
    let close = matching_bracket(&tokens, open);
    let parameters = split_arguments(tokens.get(open + 1..close)?)
        .into_iter()
        .map(|parameter| {
            let end = parameter
                .iter()
                .position(|token| token.is(b'='))
                .unwrap_or(parameter.len());
            let mut parameter = &parameter[..end];
            if let [rest @ .., before, last] = parameter
                && last.is_identifier()
                && before.kind != TokenKind::PathSeparator
                && !(rest.is_empty()
                    && matches!(before.text(&source), "const" | "class" | "struct"))
            {
                parameter = &parameter[..parameter.len() - 1];
            }
            let indirections = parameter
                .iter()
                .filter(|token| token.is(b'*') || token.is(b'&'))
                .count();
            format!("{}{indirections}", type_text(&source, parameter))
        })
        .collect();
    Some(parameters)
}

/// Platform variants of a function, such as `FWindowsPlatformMisc.cpp` beside
/// `FMacPlatformMisc.cpp`, share a class only in how they are written. Of equal
/// signatures, keeps the one that shares most of its path with `path`.
fn keep_nearest_variant(candidates: &mut Vec<Found>, path: &str) {
    let shared = |other: &str| {
        path.split('/')
            .zip(other.split('/'))
            .take_while(|(left, right)| left == right)
            .count()
    };
    candidates.sort_by_key(|found| std::cmp::Reverse(shared(&found.path)));
    let mut kept: Vec<Found> = Vec::new();
    for candidate in candidates.drain(..) {
        // Overloads in one file are different functions.
        let is_variant = kept.iter().any(|found| {
            found.path != candidate.path
                && found.symbol.container == candidate.symbol.container
                && found.symbol.min_arguments == candidate.symbol.min_arguments
                && found.symbol.max_arguments == candidate.symbol.max_arguments
        });
        if !is_variant {
            kept.push(candidate);
        }
    }
    *candidates = kept;
}

struct Query<'a> {
    resolver: &'a Resolver<'a>,
    document: &'a Document,
}

impl Query<'_> {
    fn enclosing(&self, token: usize) -> &str {
        self.document
            .tokens
            .get(token)
            .and_then(|token| self.document.body_at(token.start))
            .map_or("", |body| body.container.as_str())
    }

    fn target(&self, token: usize, depth: usize) -> Option<Target> {
        let document = self.document;
        let name = document.text(token);
        if name.is_empty() || is_keyword(name.as_bytes()) {
            return None;
        }
        let here = document.token(token)?;
        let column = column_at(&document.source, here.start);
        let declared = document.symbols.symbols.iter().find(|symbol| {
            symbol.line == here.line
                && (symbol.column == column
                    // The `~` of a destructor belongs to its name.
                    || (symbol.name.starts_with('~') && symbol.column + 1 == column))
        });
        if let Some(symbol) = declared
            && symbol.name.trim_start_matches('~') == name
        {
            return Some(Target::Symbols(self.same_entity(symbol)));
        }
        if token >= document.tokens.len() {
            return non_empty(self.globals(name, ""));
        }
        let previous = token.checked_sub(1);
        let previous_kind = previous
            .and_then(|index| document.tokens.get(index))
            .map(|token| token.kind);
        match previous_kind {
            Some(TokenKind::PathSeparator) => {
                let members = self.qualified(token, depth);
                non_empty(members)
            }
            Some(TokenKind::Arrow | TokenKind::Punctuation(b'.')) => {
                let members = self.member_access(token, depth);
                if !members.is_empty() {
                    return non_empty(members);
                }
                // There are few shader types to confuse, and built-in ones are known.
                if document.is_shader
                    && (is_swizzle(name)
                        || token
                            .checked_sub(2)
                            .and_then(|object| self.expression_type(object, depth + 1))
                            .is_some())
                {
                    return None;
                }
                // The object's type is unknown; a name used by one class needs none.
                let found = self.resolver.symbols_named(name);
                let members: Vec<&Found> = found
                    .iter()
                    .filter(|found| {
                        matches!(found.symbol.kind, SymbolKind::Method | SymbolKind::Field)
                    })
                    .collect();
                let first = members.first()?;
                members
                    .iter()
                    .all(|found| found.symbol.container == first.symbol.container)
                    .then(|| Target::Symbols(members.into_iter().cloned().collect()))
            }
            _ => {
                if let Some(functions) = self.property_function(token, name) {
                    return (!functions.is_empty()).then_some(Target::Symbols(functions));
                }
                if let Some(local) = self.local(token, name) {
                    return Some(Target::Local(local));
                }
                non_empty(self.unqualified(token, name))
            }
        }
    }

    /// `OnRep_Ammo` in `UPROPERTY(ReplicatedUsing = OnRep_Ammo)`: a member of the
    /// class that declares the property.
    fn property_function(&self, token: usize, name: &str) -> Option<Vec<Found>> {
        let document = self.document;
        let key = token.checked_sub(2)?;
        if !document.is(key + 1, b'=')
            || !PROPERTY_FUNCTIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(document.text(key)))
        {
            return None;
        }
        let here = document.token(token)?;
        let column = column_at(&document.source, here.start);
        let property = document
            .symbols
            .symbols
            .iter()
            .filter(|symbol| (symbol.line, symbol.column) > (here.line, column))
            .min_by_key(|symbol| (symbol.line, symbol.column))
            .filter(|symbol| symbol.kind == SymbolKind::Field)?;
        let property = Found {
            path: document.path.clone(),
            symbol: property.clone(),
        };
        Some(self.resolver.related_members(name, &[property]))
    }

    /// The declaration and definitions of a symbol declared in this document.
    fn same_entity(&self, symbol: &Symbol) -> Vec<Found> {
        let same: Vec<Found> = self
            .resolver
            .symbols_named(&symbol.name)
            .iter()
            .filter(|found| {
                (found.symbol.kind == symbol.kind
                    || (found.symbol.kind.is_function() && symbol.kind.is_function()))
                    && (path_matches(&found.symbol.container, &symbol.container)
                        || (!found.symbol.container.is_empty()
                            && path_matches(&symbol.container, &found.symbol.container)))
                    && (symbol.kind != SymbolKind::Macro || found.symbol.container.is_empty())
            })
            .cloned()
            .collect();
        if same.is_empty() {
            vec![Found {
                path: self.document.path.clone(),
                symbol: symbol.clone(),
            }]
        } else {
            same
        }
    }

    /// `A::B<C>::Name`: the members of what comes before `Name`.
    fn qualified(&self, token: usize, depth: usize) -> Vec<Member> {
        let document = self.document;
        let name = document.text(token);
        let mut start = token;
        while start >= 2 && document.tokens[start - 1].kind == TokenKind::PathSeparator {
            let mut end = start - 2;
            if document.is(end, b'>') {
                match matching_angle_backwards(&document.tokens, end) {
                    Some(open) if open > 0 => end = open - 1,
                    _ => break,
                }
            }
            if !document.tokens[end].is_identifier() || is_keyword(document.text(end).as_bytes()) {
                break;
            }
            start = end;
        }
        let enclosing = self.enclosing(token);
        if start + 1 >= token {
            // `::Name`
            return self.globals(name, "");
        }
        let path = type_text(&document.source, &document.tokens[start..token - 1]);
        let Some(mut scope) = TypeRef::parse(&path) else {
            return Vec::new();
        };
        if let Some(class) = self.special_class(&scope.name, enclosing) {
            scope = class;
        }
        if depth < DEPTH_LIMIT {
            let members = self.resolver.members(&scope, name, enclosing, 0);
            if !members.is_empty() {
                return members;
            }
        }
        // A namespace, or an enum named by its namespace: `ECollisionChannel::Type`.
        self.resolver
            .symbols_named(name)
            .iter()
            .filter(|found| path_matches(&found.symbol.container, &scope.name))
            .map(|found| Member {
                found: found.clone(),
                parameters: Vec::new(),
                arguments: Vec::new(),
            })
            .collect()
    }

    /// `Super` and `ThisClass`, which `GENERATED_BODY()` declares.
    fn special_class(&self, name: &str, enclosing: &str) -> Option<TypeRef> {
        let class = TypeRef::parse(enclosing)?;
        match name {
            "ThisClass" => Some(class),
            "Super" => {
                let record = self.resolver.record(&class, enclosing, 0)?;
                TypeRef::parse(record.bases().first()?)
            }
            _ => None,
        }
    }

    fn member_access(&self, token: usize, depth: usize) -> Vec<Member> {
        let Some(object_end) = token.checked_sub(2) else {
            return Vec::new();
        };
        let Some(mut object) = self.expression_type(object_end, depth + 1) else {
            return Vec::new();
        };
        let enclosing = self.enclosing(token);
        if self.document.tokens[token - 1].kind == TokenKind::Arrow
            && let Some(pointee) = self.pointee(&object, enclosing)
        {
            object = pointee;
        }
        self.resolver
            .members(&object, self.document.text(token), enclosing, 0)
    }

    /// What `->` reaches through a smart pointer, Unreal's or the project's own.
    fn pointee(&self, object: &TypeRef, enclosing: &str) -> Option<TypeRef> {
        object.pointee().or_else(|| {
            self.resolver
                .members(object, "operator->", enclosing, 0)
                .iter()
                .find_map(|member| self.resolver.member_type(member, &[]))
        })
    }

    /// Members of the enclosing class, then names in the enclosing namespaces.
    fn unqualified(&self, token: usize, name: &str) -> Vec<Member> {
        let enclosing = self.enclosing(token);
        if let Some(class) = self.special_class(name, enclosing)
            && let Some(record) = self.resolver.record(&class, enclosing, 0)
        {
            return vec![Member {
                found: record.found,
                parameters: Vec::new(),
                arguments: Vec::new(),
            }];
        }
        if matches!(name, "Super" | "ThisClass") {
            // Many classes declare these themselves; none of those is this one.
            return Vec::new();
        }
        let mut scope = enclosing;
        while !scope.is_empty() {
            if let Some(class) = TypeRef::parse(scope) {
                let members = self.resolver.members(&class, name, scope, 0);
                if !members.is_empty() {
                    return members;
                }
            }
            scope = scope.rsplit_once("::").map_or("", |(outer, _)| outer);
        }
        self.globals(name, enclosing)
    }

    fn globals(&self, name: &str, enclosing: &str) -> Vec<Member> {
        let found = self.resolver.symbols_named(name);
        let is_visible = |container: &str| {
            container.is_empty()
                || enclosing == container
                || enclosing
                    .strip_prefix(container)
                    .is_some_and(|rest| rest.starts_with("::"))
        };
        let candidates: Vec<&Found> = found
            .iter()
            .filter(|found| !matches!(found.symbol.kind, SymbolKind::Method | SymbolKind::Field))
            .collect();
        let has_visible = candidates
            .iter()
            .any(|found| is_visible(&found.symbol.container));
        candidates
            .into_iter()
            .filter(|found| !has_visible || is_visible(&found.symbol.container))
            .map(|found| Member {
                found: found.clone(),
                parameters: Vec::new(),
                arguments: Vec::new(),
            })
            .collect()
    }

    /// The token that declares `name` as a local variable or parameter before
    /// `token`, in a block that is still open there.
    fn local(&self, token: usize, name: &str) -> Option<usize> {
        let document = self.document;
        let offset = document.tokens.get(token)?.start;
        let body = document.body_at(offset)?;
        let start = document
            .tokens
            .partition_point(|token| token.start < body.start);
        let mut blocks: Vec<Option<usize>> = vec![None];
        for index in start..=token {
            match document.tokens[index].kind {
                TokenKind::Punctuation(b'{') => blocks.push(None),
                TokenKind::Punctuation(b'}') => {
                    if blocks.len() > 1 {
                        blocks.pop();
                    }
                }
                TokenKind::Identifier
                    if document.text(index) == name && self.declares_local(index, start) =>
                {
                    if let Some(block) = blocks.last_mut() {
                        *block = Some(index);
                    }
                }
                _ => {}
            }
        }
        blocks.into_iter().rev().flatten().next()
    }

    fn declares_local(&self, index: usize, start: usize) -> bool {
        let document = self.document;
        let follows = document.tokens.get(index + 1).is_some_and(|next| {
            matches!(
                next.kind,
                TokenKind::Punctuation(b'=' | b';' | b'(' | b'{' | b',' | b')' | b':' | b'[')
            )
        });
        if self.structured_binding(index).is_some() {
            return true;
        }
        if !follows {
            return false;
        }
        let Some((type_start, type_end)) = self.declared_type(index, start) else {
            return false;
        };
        let has_operator = type_end + 1 < index;
        let last = document.text(type_end);
        if document.tokens[type_end].is_identifier() {
            if matches!(
                last,
                "return"
                    | "new"
                    | "delete"
                    | "else"
                    | "goto"
                    | "case"
                    | "throw"
                    | "typename"
                    | "using"
                    | "namespace"
                    | "class"
                    | "struct"
                    | "enum"
                    | "operator"
                    | "in"
            ) {
                return false;
            }
        }
        if type_start == type_end
            && is_macro_name(last)
            && document.tokens[type_end].line != document.tokens[index].line
        {
            // A macro that is a whole statement, then an assignment.
            return false;
        }
        // `>` followed by `&` or `*` cannot be a comparison.
        if !has_operator || document.is(type_end, b'>') {
            return true;
        }
        // `Flags & Mask` looks like a declaration until `Flags` is known not to be a type.
        is_builtin_type(last)
            // A statement that begins `Name* Other` multiplies nothing.
            || type_start == 0
            || matches!(
                document.tokens[type_start - 1].kind,
                TokenKind::Punctuation(b';' | b'{' | b'}')
            )
            || self
                .resolver
                .symbols_named(last)
                .iter()
                .any(|found| found.symbol.kind.is_type())
            // `class UFoo* Foo`, for a class outside the index.
            || matches!(document.text(type_start - 1), "class" | "struct" | "const")
    }

    /// The tokens of the type in front of a declared name.
    fn declared_type(&self, name: usize, start: usize) -> Option<(usize, usize)> {
        let document = self.document;
        let mut end = name.checked_sub(1)?;
        while document.is(end, b'*') || document.is(end, b'&') || document.text(end) == "const" {
            end = end.checked_sub(1)?;
        }
        if end < start {
            return None;
        }
        if document.is(end, b',') {
            return self.first_declarator_type(end, start);
        }
        let mut first = end;
        loop {
            if document.is(first, b'>') {
                first = matching_angle_backwards(&document.tokens, first)?.checked_sub(1)?;
            }
            if !document.tokens[first].is_identifier() || first < start {
                return None;
            }
            if first >= 2
                && document.tokens[first - 1].kind == TokenKind::PathSeparator
                && (document.tokens[first - 2].is_identifier() || document.is(first - 2, b'>'))
            {
                first -= 2;
            } else {
                return Some((first, end));
            }
        }
    }

    /// The type of `int32 First = 1, *Second`, from the comma before `Second`.
    fn first_declarator_type(&self, comma: usize, start: usize) -> Option<(usize, usize)> {
        let document = self.document;
        let mut first = comma;
        let mut index = comma;
        loop {
            match document.tokens[index].kind {
                TokenKind::Punctuation(b')' | b']' | b'}') => {
                    index = matching_bracket_backwards(&document.tokens, index)?;
                }
                TokenKind::Punctuation(b';' | b'{') => break,
                // An argument or parameter, which has its own type.
                TokenKind::Punctuation(b'(' | b'[') => return None,
                // Member initializers.
                TokenKind::Punctuation(b':') => return None,
                TokenKind::Punctuation(b',') => first = index,
                _ => {}
            }
            if index <= start {
                break;
            }
            index -= 1;
        }
        let mut name = index + 1;
        while name < first {
            let token = document.tokens[name];
            if token.is(b'(') || token.is(b'[') || token.is(b'{') {
                name = matching_bracket(&document.tokens, name);
            } else if token.is_identifier() && self.declares_local(name, start) {
                return self.declared_type(name, start);
            }
            name += 1;
        }
        None
    }

    /// `auto& [Key, Value]`: the position in the list and its closing bracket.
    fn structured_binding(&self, index: usize) -> Option<(usize, usize)> {
        let document = self.document;
        let mut open = index.checked_sub(1)?;
        let mut position = 0;
        while !document.is(open, b'[') {
            if document.is(open, b',') {
                position += 1;
            } else if !document.tokens[open].is_identifier() {
                return None;
            }
            open = open.checked_sub(1)?;
        }
        let mut before = open.checked_sub(1)?;
        while document.is(before, b'&') {
            before = before.checked_sub(1)?;
        }
        (document.text(before) == "auto")
            .then(|| (position, matching_bracket(&document.tokens, open)))
    }

    fn local_type(&self, declaration: usize, depth: usize) -> Option<TypeRef> {
        let document = self.document;
        if let Some((position, close)) = self.structured_binding(declaration) {
            let value = self.initializer_type(close, depth)?;
            return value.argument(position);
        }
        let (start, end) = self.declared_type(declaration, 0)?;
        let text = type_text(&document.source, &document.tokens[start..=end]);
        if text.is_empty() || text == "auto" {
            return self.initializer_type(declaration, depth);
        }
        let type_ref = TypeRef::parse(&text)?;
        Some(
            self.special_class(&type_ref.name, self.enclosing(declaration))
                .unwrap_or(type_ref),
        )
    }

    /// The type of `= value` after a name, or of an element for `: container`.
    fn initializer_type(&self, name: usize, depth: usize) -> Option<TypeRef> {
        let document = self.document;
        let is_loop = document.is(name + 1, b':');
        if !is_loop && !document.is(name + 1, b'=') {
            return None;
        }
        let mut end = name + 2;
        while let Some(token) = document.tokens.get(end) {
            match token.kind {
                TokenKind::Punctuation(b'(' | b'[' | b'{') => {
                    end = matching_bracket(&document.tokens, end);
                }
                TokenKind::Punctuation(b')' | b';' | b',' | b'}') => break,
                TokenKind::Punctuation(b'<') => {
                    end = matching_angle(&document.tokens, end).unwrap_or(end);
                }
                _ => {}
            }
            end += 1;
        }
        let value = self.expression_type(end - 1, depth + 1)?;
        if !is_loop {
            return Some(value);
        }
        let value = self.canonical(value, name);
        if matches!(value.short_name(), "TMap" | "TMultiMap" | "TSortedMap") {
            return Some(TypeRef {
                name: "TPair".into(),
                ..value
            });
        }
        value.argument(0)
    }

    /// Looks through aliases to a type with template arguments.
    fn canonical(&self, type_ref: TypeRef, token: usize) -> TypeRef {
        if !type_ref.arguments.is_empty() {
            return type_ref;
        }
        let found = self.resolver.symbols_named(type_ref.short_name());
        let enclosing = self.enclosing(token);
        found
            .iter()
            .filter(|found| found.symbol.kind == SymbolKind::Alias)
            .max_by_key(|found| (enclosing.starts_with(&found.symbol.container), 0))
            .and_then(|found| TypeRef::parse(split_template(&found.symbol.type_name).1))
            .unwrap_or(type_ref)
    }

    /// The type of the expression whose last token is `end`.
    fn expression_type(&self, end: usize, depth: usize) -> Option<TypeRef> {
        if depth > DEPTH_LIMIT {
            return None;
        }
        let document = self.document;
        let token = document.tokens.get(end)?;
        match token.kind {
            TokenKind::Identifier => {
                if document.text(end) == "this" {
                    return TypeRef::parse(self.enclosing(end));
                }
                self.name_type(end, &[], false, depth)
            }
            TokenKind::Punctuation(b')') => {
                let open = matching_bracket_backwards(&document.tokens, end)?;
                let mut callee = open.checked_sub(1)?;
                let mut arguments = Vec::new();
                if document.is(callee, b'>') {
                    let angle = matching_angle_backwards(&document.tokens, callee)?;
                    arguments = split_arguments(&document.tokens[angle + 1..callee])
                        .into_iter()
                        .map(|argument| type_text(&document.source, argument))
                        .collect();
                    callee = angle.checked_sub(1)?;
                }
                let name = document.text(callee);
                if name.ends_with("_cast") {
                    return TypeRef::parse(arguments.first()?);
                }
                if !document.tokens[callee].is_identifier()
                    || matches!(name, "return" | "if" | "while" | "case")
                {
                    // `(*Value)`
                    return self.expression_type(end.checked_sub(1)?, depth + 1);
                }
                self.name_type(callee, &arguments, true, depth)
            }
            TokenKind::Punctuation(b']') => {
                let open = matching_bracket_backwards(&document.tokens, end)?;
                let container = self.expression_type(open.checked_sub(1)?, depth + 1)?;
                let container = self.canonical(container, end);
                match container.short_name() {
                    "TMap" | "TSortedMap" => container.argument(1),
                    _ if container.arguments.is_empty() => Some(container),
                    _ => container.argument(0),
                }
            }
            TokenKind::Punctuation(b'}') => {
                let open = matching_bracket_backwards(&document.tokens, end)?;
                let name = open.checked_sub(1)?;
                document.tokens[name]
                    .is_identifier()
                    .then(|| TypeRef::parse(document.text(name)))?
            }
            _ => None,
        }
    }

    /// The type of a variable, or of what a call to a function returns.
    fn name_type(
        &self,
        token: usize,
        arguments: &[String],
        is_call: bool,
        depth: usize,
    ) -> Option<TypeRef> {
        let document = self.document;
        let name = document.text(token);
        let previous = token
            .checked_sub(1)
            .and_then(|index| document.tokens.get(index))
            .map(|token| token.kind);
        let members = match previous {
            Some(TokenKind::Arrow | TokenKind::Punctuation(b'.')) => {
                let mut object = self.expression_type(token.checked_sub(2)?, depth + 1)?;
                let enclosing = self.enclosing(token);
                let is_arrow = previous == Some(TokenKind::Arrow);
                if !is_arrow && is_call && object.pointee().is_some() {
                    if POINTER_GETTERS.contains(&name) {
                        return object.pointee();
                    }
                } else if is_arrow && let Some(pointee) = self.pointee(&object, enclosing) {
                    object = pointee;
                }
                if object.short_name() == "TSubclassOf" && name == "GetDefaultObject" {
                    return object.argument(0);
                }
                let object = self.canonical(object, token);
                if is_call && !object.arguments.is_empty() {
                    // Their declarations return `ElementType` or use traits.
                    let is_map = matches!(object.short_name(), "TMap" | "TSortedMap");
                    match name {
                        "Find" | "FindRef" | "FindChecked" | "FindOrAdd" | "Add" if is_map => {
                            return object.argument(1);
                        }
                        "Last"
                        | "Top"
                        | "Pop"
                        | "AddDefaulted_GetRef"
                        | "Add_GetRef"
                        | "Emplace_GetRef"
                        | "GetData"
                        | "FindByPredicate"
                        | "FindByKey"
                        | "InsertDefaulted_GetRef"
                        | "AddZeroed_GetRef" => return object.argument(0),
                        _ => {}
                    }
                }
                self.resolver.members(&object, name, enclosing, 0)
            }
            Some(TokenKind::PathSeparator) => self.qualified(token, depth + 1),
            _ => {
                if let Some(declaration) = self.local(token, name) {
                    if declaration == token {
                        return None;
                    }
                    return self.local_type(declaration, depth + 1);
                }
                self.unqualified(token, name)
            }
        };
        if let Some(class) = members
            .iter()
            .find(|member| member.found.symbol.kind.is_type())
        {
            // `FVector(0)`
            return Some(TypeRef {
                name: join(&class.found.symbol.container, &class.found.symbol.name),
                arguments: arguments.to_vec(),
                ..TypeRef::default()
            });
        }
        if let Some(argument) = arguments.first()
            && !members.iter().any(|member| {
                // `Cast<T>` and `NewObject<T>` return their argument; a function that
                // names another type does not.
                let (parameters, text) = split_template(&member.found.symbol.type_name);
                !text.is_empty()
                    && !matches!(text, "auto" | "decltype")
                    && !text.contains("::")
                    && !parameters.iter().any(|parameter| {
                        substitute(text, std::slice::from_ref(parameter), &["\u{1}".into()]) != text
                    })
            })
        {
            return TypeRef::parse(argument);
        }
        let members = if is_call {
            let count = self.argument_count(token);
            let matching: Vec<Member> = members
                .iter()
                .filter(|member| accepts(&member.found.symbol, count))
                .map(|member| Member {
                    found: member.found.clone(),
                    parameters: member.parameters.clone(),
                    arguments: member.arguments.clone(),
                })
                .collect();
            if matching.is_empty() {
                members
            } else {
                matching
            }
        } else {
            members
        };
        members
            .iter()
            .find_map(|member| self.resolver.member_type(member, arguments))
    }

    /// How many arguments the call at `token` passes, if it is a call.
    fn argument_count(&self, token: usize) -> Option<usize> {
        let document = self.document;
        let mut open = token + 1;
        if document.is(open, b'<') {
            open = matching_angle(&document.tokens, open)? + 1;
        }
        if !document.is(open, b'(') {
            return None;
        }
        let close = matching_bracket(&document.tokens, open);
        Some(split_arguments(document.tokens.get(open + 1..close)?).len())
    }

    fn with_argument_count(&self, found: Vec<Found>, token: usize) -> Vec<Found> {
        let count = self.argument_count(token);
        let matching: Vec<Found> = found
            .iter()
            .filter(|found| accepts(&found.symbol, count))
            .cloned()
            .collect();
        // Default arguments are only written on the declaration.
        let declared: Vec<Found> = found
            .iter()
            .filter(|other| {
                matching.iter().any(|matching| {
                    matching.symbol.container == other.symbol.container
                        && matching.symbol.max_arguments == other.symbol.max_arguments
                })
            })
            .cloned()
            .collect();
        if declared.is_empty() { found } else { declared }
    }
}

fn accepts(symbol: &Symbol, count: Option<usize>) -> bool {
    match count {
        Some(count) if symbol.kind.is_function() => {
            (usize::from(symbol.min_arguments)..=usize::from(symbol.max_arguments)).contains(&count)
        }
        _ => true,
    }
}

fn non_empty(members: Vec<Member>) -> Option<Target> {
    (!members.is_empty())
        .then(|| Target::Symbols(members.into_iter().map(|member| member.found).collect()))
}

/// `Color.rgb`, `Position.xy`
fn is_swizzle(name: &str) -> bool {
    name.len() <= 4
        && ["xyzw", "rgba"]
            .iter()
            .any(|components| name.chars().all(|letter| components.contains(letter)))
}

fn is_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "auto"
            | "bool"
            | "char"
            | "double"
            | "float"
            | "int"
            | "long"
            | "short"
            | "signed"
            | "unsigned"
            | "void"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "TCHAR"
            | "ANSICHAR"
            | "WIDECHAR"
            | "SIZE_T"
    )
}
