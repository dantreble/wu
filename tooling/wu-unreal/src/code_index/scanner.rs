//! Finds the symbols a C++ file declares without preprocessing or compiling it.
//!
//! Unreal's macros are the reason this is not a grammar: `UCLASS()`,
//! `ENGINE_API` and `GENERATED_BODY()` are not valid C++ until expanded. The
//! scanner skips the ones that only decorate a declaration and reads names out
//! of the ones that declare something, such as `DECLARE_DELEGATE(FOnFire)`.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SymbolKind {
    Class,
    Struct,
    Union,
    Enum,
    Enumerator,
    Function,
    Method,
    Field,
    Variable,
    Alias,
    Macro,
}

impl SymbolKind {
    pub const ALL: [Self; 11] = [
        Self::Class,
        Self::Struct,
        Self::Union,
        Self::Enum,
        Self::Enumerator,
        Self::Function,
        Self::Method,
        Self::Field,
        Self::Variable,
        Self::Alias,
        Self::Macro,
    ];

    pub fn is_type(self) -> bool {
        matches!(
            self,
            Self::Class | Self::Struct | Self::Union | Self::Enum | Self::Alias
        )
    }

    pub fn is_record(self) -> bool {
        matches!(self, Self::Class | Self::Struct | Self::Union)
    }

    pub fn is_function(self) -> bool {
        matches!(self, Self::Function | Self::Method)
    }
}

/// The symbol has its body or value here, rather than being only declared.
pub const DEFINITION: u8 = 1;
/// A specialization such as `struct TIsPODType<FName>`; lookups prefer the template.
pub const SPECIALIZATION: u8 = 2;
pub const VIRTUAL: u8 = 4;
/// Declared with `UCLASS(…)`.
pub const UNREAL_CLASS: u8 = 8;
/// Other modules can link to the class: `MinimalAPI`, or a macro like `ENGINE_API`.
pub const EXPORTED: u8 = 16;
pub const FINAL: u8 = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    /// Enclosing namespaces and classes: `UE::Math::TVector`.
    pub container: String,
    /// Return or value type, bases for a class, or target for an alias. Template
    /// parameters come first: `<T,Allocator>TArrayBase<T>`.
    pub type_name: String,
    pub kind: SymbolKind,
    pub flags: u8,
    pub line: u32,
    /// In UTF-16 code units, as language servers count.
    pub column: u32,
    pub min_arguments: u8,
    pub max_arguments: u8,
}

/// Where a function's parameters and body are, to look up its local variables.
#[derive(Clone, Debug)]
pub struct Body {
    pub start: usize,
    pub end: usize,
    pub container: String,
}

#[derive(Default)]
pub struct FileSymbols {
    pub symbols: Vec<Symbol>,
    pub bodies: Vec<Body>,
    /// Hashes of the distinct identifiers in the file, sorted.
    pub identifiers: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Identifier,
    Number,
    String,
    /// `::`
    PathSeparator,
    /// `->`
    Arrow,
    /// Two-character operators, so that `==` is never mistaken for `=`.
    Operator,
    Punctuation(u8),
}

#[derive(Clone, Copy, Debug)]
pub struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
    pub line: u32,
}

impl Token {
    pub fn is(&self, byte: u8) -> bool {
        self.kind == TokenKind::Punctuation(byte)
    }

    pub fn is_identifier(&self) -> bool {
        self.kind == TokenKind::Identifier
    }

    pub fn text<'a>(&self, source: &'a [u8]) -> &'a str {
        source
            .get(self.start..self.end)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or("")
    }
}

pub fn identifier_hash(identifier: &[u8]) -> u32 {
    identifier.iter().fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    })
}

pub fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

/// UTF-16 length of the text between the start of the line and `offset`.
pub fn column_at(source: &[u8], offset: usize) -> u32 {
    let start = source[..offset]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    let line = &source[start..offset];
    if line.is_ascii() {
        line.len() as u32
    } else {
        String::from_utf8_lossy(line).encode_utf16().count() as u32
    }
}

/// A macro's name, and the first and last token of each argument.
type MacroCall = (Token, Vec<(Token, Token)>);

/// Splits C++ into tokens, leaving out comments. Preprocessor lines are left in
/// as their tokens, starting with `#`.
pub struct Lexer<'a> {
    source: &'a [u8],
    position: usize,
    end: usize,
    line: u32,
    at_line_start: bool,
}

impl<'a> Lexer<'a> {
    pub fn new(source: &'a [u8]) -> Self {
        // UTF-8 byte order mark.
        let position = if source.starts_with(&[0xef, 0xbb, 0xbf]) {
            3
        } else {
            0
        };
        Self {
            source,
            position,
            end: source.len(),
            line: 0,
            at_line_start: true,
        }
    }

    fn byte(&self, offset: usize) -> u8 {
        let index = self.position + offset;
        if index < self.end {
            self.source[index]
        } else {
            0
        }
    }

    fn advance_quoted(&mut self, quote: u8) {
        self.position += 1;
        while self.position < self.end {
            match self.source[self.position] {
                b'\\' => {
                    if self.byte(1) == b'\n' {
                        self.line += 1;
                    }
                    self.position += 2;
                }
                // An apostrophe in an `#error` line, not a literal.
                b'\n' => break,
                byte => {
                    self.position += 1;
                    if byte == quote {
                        break;
                    }
                }
            }
        }
        self.position = self.position.min(self.end);
    }

    /// `R"delimiter(…)delimiter"`, positioned at the quote.
    fn advance_raw_string(&mut self) {
        let start = self.position + 1;
        let Some(open) = self.source[start..self.end]
            .iter()
            .take(17)
            .position(|byte| *byte == b'(')
        else {
            return self.advance_quoted(b'"');
        };
        let mut terminator = vec![b')'];
        terminator.extend_from_slice(&self.source[start..start + open]);
        terminator.push(b'"');
        while self.position < self.end {
            if self.source[self.position..self.end].starts_with(&terminator) {
                self.position += terminator.len();
                return;
            }
            if self.source[self.position] == b'\n' {
                self.line += 1;
            }
            self.position += 1;
        }
    }

    /// End of the preprocessor line being read, past continuations and comments.
    fn directive_end(&self) -> usize {
        let mut index = self.position;
        while index < self.end {
            match self.source[index] {
                b'\n' => {
                    let before = self.source[..index].strip_suffix(b"\r");
                    if !before.unwrap_or(&self.source[..index]).ends_with(b"\\") {
                        return index;
                    }
                }
                b'/' if self.source.get(index + 1) == Some(&b'*') => {
                    let comment = &self.source[index + 2..self.end];
                    match comment.windows(2).position(|pair| pair == b"*/") {
                        Some(length) => index += length + 3,
                        None => return self.end,
                    }
                }
                b'/' if self.source.get(index + 1) == Some(&b'/') => {
                    return self.source[index..self.end]
                        .iter()
                        .position(|byte| *byte == b'\n')
                        .map_or(self.end, |length| index + length);
                }
                _ => {}
            }
            index += 1;
        }
        self.end
    }
}

impl Iterator for Lexer<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        loop {
            if self.position >= self.end {
                return None;
            }
            match self.source[self.position] {
                b'\n' => {
                    self.line += 1;
                    self.at_line_start = true;
                    self.position += 1;
                }
                byte if byte <= b' ' => self.position += 1,
                b'\\' => self.position += 1,
                b'/' if self.byte(1) == b'/' => {
                    while self.position < self.end && self.source[self.position] != b'\n' {
                        self.position += 1;
                    }
                }
                b'/' if self.byte(1) == b'*' => {
                    self.position += 2;
                    while self.position < self.end {
                        match self.source[self.position] {
                            b'*' if self.byte(1) == b'/' => {
                                self.position += 2;
                                break;
                            }
                            b'\n' => self.line += 1,
                            _ => {}
                        }
                        self.position += 1;
                    }
                }
                _ => break,
            }
        }

        let start = self.position;
        let line = self.line;
        let first = self.source[start];
        let line_start = std::mem::replace(&mut self.at_line_start, false);
        let kind = if is_identifier_byte(first) && !first.is_ascii_digit() {
            while self.position < self.end && is_identifier_byte(self.source[self.position]) {
                self.position += 1;
            }
            if self.byte(0) == b'"'
                && matches!(
                    &self.source[start..self.position],
                    b"R" | b"LR" | b"uR" | b"UR" | b"u8R"
                )
            {
                self.advance_raw_string();
                TokenKind::String
            } else {
                TokenKind::Identifier
            }
        } else if first.is_ascii_digit() {
            while self.position < self.end
                && (is_identifier_byte(self.source[self.position])
                    || matches!(self.source[self.position], b'.' | b'\''))
            {
                self.position += 1;
            }
            TokenKind::Number
        } else if first == b'"' || first == b'\'' {
            self.advance_quoted(first);
            TokenKind::String
        } else {
            let second = self.byte(1);
            let kind = match (first, second) {
                (b':', b':') => TokenKind::PathSeparator,
                (b'-', b'>') => TokenKind::Arrow,
                (b'=' | b'!' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/' | b'|' | b'^', b'=')
                | (b'|', b'|')
                | (b'+', b'+')
                | (b'-', b'-') => TokenKind::Operator,
                (b'#', _) if !line_start => TokenKind::Operator,
                _ => TokenKind::Punctuation(first),
            };
            let paired = matches!(kind, TokenKind::PathSeparator | TokenKind::Arrow)
                || (kind == TokenKind::Operator && first != b'#');
            self.position += if paired { 2 } else { 1 };
            kind
        };
        Some(Token {
            kind,
            start,
            end: self.position,
            line,
        })
    }
}

/// Tokenizes a file, with the tokens of preprocessor lines kept apart because
/// they can stand anywhere, even inside an expression.
pub fn tokenize(source: &[u8]) -> (Vec<Token>, Vec<Token>) {
    let mut lexer = Lexer::new(source);
    let mut tokens = Vec::new();
    let mut directives = Vec::new();
    while let Some(token) = lexer.next() {
        if !token.is(b'#') {
            tokens.push(token);
            continue;
        }
        let end = lexer.directive_end();
        let outer_end = std::mem::replace(&mut lexer.end, end);
        directives.extend(lexer.by_ref());
        lexer.position = end;
        lexer.end = outer_end;
    }
    (tokens, directives)
}

struct Scope {
    /// Length of the container path outside this scope.
    outer_length: usize,
    kind: ScopeKind,
    name: String,
    is_typedef: bool,
    first_symbol: usize,
}

/// A type whose body just closed, for the names in `struct { … } Name;`.
struct ClosedType {
    name: String,
    is_typedef: bool,
    /// Its members, among the symbols found so far.
    members: std::ops::Range<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Namespace,
    Class,
}

pub struct Scanner<'a> {
    source: &'a [u8],
    lexer: Lexer<'a>,
    peeked: Option<Token>,
    output: FileSymbols,
    container: String,
    scopes: Vec<Scope>,
    /// Scope depth at each open `#if`.
    conditions: Vec<usize>,
    statement: Vec<Token>,
    closed_type: Option<ClosedType>,
}

pub fn scan(source: &[u8]) -> FileSymbols {
    let mut scanner = Scanner {
        source,
        lexer: Lexer::new(source),
        peeked: None,
        output: FileSymbols::default(),
        container: String::new(),
        scopes: Vec::new(),
        conditions: Vec::new(),
        statement: Vec::new(),
        closed_type: None,
    };
    scanner.run();
    scanner.output.identifiers.sort_unstable();
    scanner.output.identifiers.dedup();
    scanner.output
}

impl<'a> Scanner<'a> {
    fn text(&self, token: Token) -> &'a str {
        token.text(self.source)
    }

    /// The next token outside preprocessor lines, whose effects are applied on the way.
    fn next(&mut self, in_body: bool) -> Option<Token> {
        if let Some(token) = self.peeked.take() {
            return Some(token);
        }
        loop {
            let token = self.lexer.next()?;
            if token.is(b'#') {
                self.directive(in_body);
                continue;
            }
            if token.is_identifier() {
                self.record_identifier(token);
            }
            return Some(token);
        }
    }

    fn peek(&mut self) -> Option<Token> {
        if self.peeked.is_none() {
            self.peeked = self.next(false);
        }
        self.peeked
    }

    fn record_identifier(&mut self, token: Token) {
        let bytes = &self.source[token.start..token.end];
        if !is_keyword(bytes) {
            self.output.identifiers.push(identifier_hash(bytes));
        }
    }

    fn directive(&mut self, in_body: bool) {
        let end = self.lexer.directive_end();
        let outer_end = std::mem::replace(&mut self.lexer.end, end);
        let name = self.lexer.next().map(|token| self.text(token));
        let mut skip_branch = false;
        match name.unwrap_or("") {
            "define" => {
                if let Some(token) = self.lexer.next().filter(Token::is_identifier) {
                    self.record_identifier(token);
                    let mut symbol = self.symbol(token, SymbolKind::Macro);
                    symbol.container.clear();
                    symbol.flags = DEFINITION;
                    symbol.type_name = self.macro_alias(token.end, end);
                    self.output.symbols.push(symbol);
                }
                self.record_directive_identifiers();
            }
            "include" | "error" | "pragma" | "warning" | "region" | "endregion" | "import" => {}
            "if" => {
                self.conditions.push(self.scopes.len());
                let first = self.lexer.next();
                let is_zero = first.is_some_and(|token| self.text(token) == "0")
                    && self.lexer.next().is_none();
                if is_zero {
                    skip_branch = true;
                } else {
                    if let Some(token) = first.filter(Token::is_identifier) {
                        self.record_identifier(token);
                    }
                    self.record_directive_identifiers();
                }
            }
            "ifdef" | "ifndef" => {
                self.conditions.push(self.scopes.len());
                self.record_directive_identifiers();
            }
            "else" | "elif" | "elifdef" | "elifndef" => {
                self.record_directive_identifiers();
                // Both branches count only if they are whole declarations.
                // Otherwise they are two versions of one, with one set of braces.
                let depth = self.conditions.last().copied().unwrap_or(0);
                skip_branch = in_body || !self.statement.is_empty() || depth != self.scopes.len();
            }
            "endif" => {
                self.conditions.pop();
            }
            _ => self.record_directive_identifiers(),
        }
        self.lexer.position = end;
        self.lexer.end = outer_end;
        // Continuation lines inside the directive.
        if skip_branch {
            self.skip_branch(name == Some("if"));
        }
    }

    /// The name in `#define VS VisualServer`, which stands for it like an alias.
    fn macro_alias(&self, start: usize, end: usize) -> String {
        let body = &self.source[start..end];
        if body.starts_with(b"(") {
            return String::new();
        }
        let tokens: Vec<Token> = Lexer::new(body).take(8).collect();
        let is_name = tokens.iter().enumerate().all(|(index, token)| {
            if index % 2 == 0 {
                token.is_identifier() && !is_keyword(&body[token.start..token.end])
            } else {
                token.kind == TokenKind::PathSeparator
            }
        });
        if is_name && tokens.len() % 2 == 1 {
            type_text(body, &tokens)
        } else {
            String::new()
        }
    }

    fn record_directive_identifiers(&mut self) {
        while let Some(token) = self.lexer.next() {
            if token.is_identifier() {
                self.record_identifier(token);
            }
        }
    }

    /// Reads past a branch for its identifiers alone. `stop_at_else` is for
    /// `#if 0`, whose `#else` is the live branch.
    fn skip_branch(&mut self, stop_at_else: bool) {
        let mut depth = 0;
        while let Some(token) = self.lexer.next() {
            if token.is_identifier() {
                self.record_identifier(token);
            }
            if !token.is(b'#') {
                continue;
            }
            let end = self.lexer.directive_end();
            let outer_end = std::mem::replace(&mut self.lexer.end, end);
            let name = self.lexer.next().map(|token| self.text(token));
            if !matches!(name, Some("include" | "error" | "pragma")) {
                self.record_directive_identifiers();
            }
            self.lexer.position = end;
            self.lexer.end = outer_end;
            match name.unwrap_or("") {
                "if" | "ifdef" | "ifndef" => depth += 1,
                "endif" if depth == 0 => {
                    self.conditions.pop();
                    return;
                }
                "endif" => depth -= 1,
                "else" | "elif" if depth == 0 && stop_at_else => return,
                _ => {}
            }
        }
    }

    fn run(&mut self) {
        while let Some(token) = self.next(false) {
            match token.kind {
                TokenKind::Punctuation(b'}') => {
                    self.finish_statement();
                    self.close_scope();
                    continue;
                }
                TokenKind::Punctuation(b';') => {
                    self.finish_statement();
                    self.closed_type = None;
                    continue;
                }
                TokenKind::Punctuation(b'{') => self.open_brace(token),
                TokenKind::Punctuation(b'(' | b'[') => {
                    self.statement.push(token);
                    self.push_group();
                }
                TokenKind::Punctuation(b'=') if !self.is_operator_name() => {
                    self.statement.push(token);
                    let first = self.statement.first().copied();
                    if first.is_none_or(|first| self.text(first) != "using") {
                        self.skip_initializer();
                    }
                }
                TokenKind::Punctuation(b':') => self.colon(token),
                TokenKind::Identifier if self.text(token) == "template" => {
                    self.statement.push(token);
                    if self.peek().is_some_and(|next| next.is(b'<')) {
                        self.push_angles();
                    }
                }
                _ => self.statement.push(token),
            }
            // Data tables, or a file this misreads; do not hold it all in memory.
            if self.statement.len() > 100_000 {
                self.statement.clear();
            }
        }
        self.finish_statement();
    }

    fn is_operator_name(&self) -> bool {
        self.statement
            .last()
            .is_some_and(|last| last.is_identifier() && self.text(*last) == "operator")
    }

    /// Pushes tokens up to the bracket that matches the one just pushed.
    fn push_group(&mut self) {
        let mut depth = 1;
        while let Some(token) = self.next(false) {
            self.statement.push(token);
            match token.kind {
                TokenKind::Punctuation(b'(' | b'[' | b'{') => depth += 1,
                TokenKind::Punctuation(b')' | b']' | b'}') => {
                    depth -= 1;
                    if depth == 0 {
                        return;
                    }
                }
                _ => {}
            }
        }
    }

    /// Pushes `<…>` after `template`, where `=` gives defaults.
    fn push_angles(&mut self) {
        let mut angles = 0;
        while let Some(token) = self.next(false) {
            match token.kind {
                TokenKind::Punctuation(b'{' | b';') => {
                    self.peeked = Some(token);
                    return;
                }
                TokenKind::Punctuation(b'(') => {
                    self.statement.push(token);
                    self.push_group();
                    continue;
                }
                TokenKind::Punctuation(b'<') => angles += 1,
                TokenKind::Punctuation(b'>') => angles -= 1,
                // `typename = T<X>=0` and similar.
                TokenKind::Operator if self.source[token.start] == b'>' => angles -= 1,
                _ => {}
            }
            self.statement.push(token);
            if angles == 0 {
                return;
            }
        }
    }

    /// Skips a value up to the `;` that ends it, or the `,` before another name.
    fn skip_initializer(&mut self) {
        let mut depth = 0;
        while let Some(token) = self.next(false) {
            match token.kind {
                TokenKind::Punctuation(b'(' | b'[' | b'{') => depth += 1,
                TokenKind::Punctuation(b')' | b']') => depth -= 1,
                TokenKind::Punctuation(b'}') => {
                    if depth == 0 {
                        self.peeked = Some(token);
                        return;
                    }
                    depth -= 1;
                }
                TokenKind::Punctuation(b';') if depth <= 0 => {
                    self.peeked = Some(token);
                    return;
                }
                _ => {}
            }
        }
    }

    fn colon(&mut self, token: Token) {
        let Some(last) = self.statement.last().copied() else {
            return;
        };
        if matches!(
            self.text(last),
            "public" | "protected" | "private" | "signals"
        ) {
            self.statement.pop();
            self.finish_statement();
            return;
        }
        let after_parameters = last.is(b')')
            || self.text(last) == "noexcept"
            || (is_macro_name(self.text(last))
                && self
                    .statement
                    .get(self.statement.len().wrapping_sub(2))
                    .is_some_and(|token| token.is(b')')));
        if after_parameters && !self.starts_with_type_keyword() {
            self.skip_member_initializers();
        } else {
            self.statement.push(token);
        }
    }

    fn starts_with_type_keyword(&self) -> bool {
        let (statement, _) = self.strip_decorations(&self.statement);
        statement
            .first()
            .is_some_and(|token| matches!(self.text(*token), "class" | "struct" | "union" | "enum"))
    }

    /// `: Super(X), Member{Y} {`, leaving the body's brace to be read next.
    fn skip_member_initializers(&mut self) {
        let mut previous_is_name = false;
        let mut depth = 0;
        while let Some(token) = self.next(false) {
            match token.kind {
                TokenKind::Punctuation(b'{') if depth == 0 && !previous_is_name => {
                    self.peeked = Some(token);
                    return;
                }
                TokenKind::Punctuation(b';') if depth == 0 => {
                    self.peeked = Some(token);
                    return;
                }
                TokenKind::Punctuation(b'(' | b'[' | b'{') => depth += 1,
                TokenKind::Punctuation(b')' | b']' | b'}') => depth -= 1,
                _ => {}
            }
            previous_is_name = token.is_identifier() || token.is(b'>');
        }
    }

    fn skip_body(&mut self) -> usize {
        let mut depth = 1;
        while let Some(token) = self.next(true) {
            match token.kind {
                TokenKind::Punctuation(b'{') => depth += 1,
                TokenKind::Punctuation(b'}') => {
                    depth -= 1;
                    if depth == 0 {
                        return token.end;
                    }
                }
                _ => {}
            }
        }
        self.source.len()
    }

    fn open_scope(&mut self, name: &str, kind: ScopeKind, is_typedef: bool) {
        self.scopes.push(Scope {
            outer_length: self.container.len(),
            kind,
            name: name.to_string(),
            is_typedef,
            first_symbol: self.output.symbols.len(),
        });
        if !name.is_empty() {
            if !self.container.is_empty() {
                self.container.push_str("::");
            }
            self.container.push_str(name);
        }
    }

    fn close_scope(&mut self) {
        let Some(scope) = self.scopes.pop() else {
            return;
        };
        self.container.truncate(scope.outer_length);
        if scope.kind == ScopeKind::Class {
            self.closed_type = Some(ClosedType {
                name: scope.name,
                is_typedef: scope.is_typedef,
                members: scope.first_symbol..self.output.symbols.len(),
            });
        }
    }

    fn in_class(&self) -> bool {
        self.scopes
            .last()
            .is_some_and(|scope| scope.kind == ScopeKind::Class)
    }

    fn open_brace(&mut self, brace: Token) {
        let statement = std::mem::take(&mut self.statement);
        let macros = self.decorating_macros(&statement);
        for (name, arguments) in &macros {
            self.declare_from_macro(*name, arguments);
        }
        let (rest, template) = self.strip_decorations(&statement);
        let first = rest.first().map_or("", |token| self.text(*token));

        if rest.iter().any(|token| self.text(*token) == "namespace") && first != "using" {
            let name = rest
                .iter()
                .skip_while(|token| self.text(**token) != "namespace")
                .skip(1)
                .filter(|token| token.is_identifier())
                .map(|token| self.text(*token))
                .filter(|name| *name != "inline" && !is_macro_name(name))
                .collect::<Vec<_>>()
                .join("::");
            self.open_scope(&name, ScopeKind::Namespace, false);
            return;
        }
        if first == "extern" && rest.len() == 2 && rest[1].kind == TokenKind::String {
            self.open_scope("", ScopeKind::Namespace, false);
            return;
        }
        if let Some(head) = self.type_head(rest) {
            let flags = self.unreal_class_flags(rest, &macros);
            self.open_type(head, &template, flags);
            return;
        }
        if let Some(function) = self.function(rest) {
            let container = self.declare_function(rest, &function, &template, true);
            let start = statement.first().map_or(brace.start, |token| token.start);
            let end = self.skip_body();
            self.output.bodies.push(Body {
                start,
                end,
                container,
            });
            return;
        }
        // `FVector Offset{0, 0, 0};`
        let ends_with_name = rest.len() > 1
            && rest
                .last()
                .is_some_and(|token| token.is_identifier() || token.is(b']'));
        self.skip_body();
        if ends_with_name {
            self.statement = statement;
        }
    }

    fn unreal_class_flags(&self, head: &[Token], macros: &[MacroCall]) -> u8 {
        let Some((_, specifiers)) = macros.iter().find(|(name, _)| self.text(*name) == "UCLASS")
        else {
            return 0;
        };
        let mut flags = UNREAL_CLASS;
        // UnrealHeaderTool reads specifiers in any casing.
        if specifiers
            .iter()
            .any(|(first, _)| self.text(*first).eq_ignore_ascii_case("MinimalAPI"))
        {
            flags |= EXPORTED;
        }
        for token in head.iter().take_while(|token| !token.is(b':')) {
            match self.text(*token) {
                "final" => flags |= FINAL,
                text if text.ends_with("_API") => flags |= EXPORTED,
                _ => {}
            }
        }
        flags
    }

    fn open_type(&mut self, head: TypeHead, template: &str, flags: u8) {
        let is_enum = head.kind == SymbolKind::Enum;
        if let Some(name) = head.name {
            let mut symbol = self.symbol(name, head.kind);
            symbol.flags = flags
                | DEFINITION
                | if head.is_specialization {
                    SPECIALIZATION
                } else {
                    0
                };
            symbol.type_name = format!("{template}{}", head.bases);
            self.qualify(&mut symbol, &head.qualifier);
            self.output.symbols.push(symbol);
        }
        if is_enum {
            self.scan_enumerators(head.name, &head.qualifier, head.is_scoped);
            self.closed_type = Some(ClosedType {
                name: head
                    .name
                    .map_or(String::new(), |name| self.text(name).to_string()),
                is_typedef: head.is_typedef,
                members: 0..0,
            });
            return;
        }
        let mut path = head.qualifier;
        if let Some(name) = head.name {
            if !path.is_empty() {
                path.push_str("::");
            }
            path.push_str(self.text(name));
        }
        self.open_scope(&path, ScopeKind::Class, head.is_typedef);
    }

    fn qualify(&self, symbol: &mut Symbol, qualifier: &str) {
        if !qualifier.is_empty() {
            if !symbol.container.is_empty() {
                symbol.container.push_str("::");
            }
            symbol.container.push_str(qualifier);
        }
    }

    /// Values of a plain `enum` belong to the scope around it, as in C++.
    fn scan_enumerators(&mut self, enum_name: Option<Token>, qualifier: &str, is_scoped: bool) {
        let enum_name = enum_name.map_or("", |name| self.text(name));
        let mut expects_name = true;
        let mut depth = 0;
        while let Some(token) = self.next(true) {
            match token.kind {
                TokenKind::Punctuation(b'(' | b'{' | b'[') => depth += 1,
                TokenKind::Punctuation(b'}') if depth == 0 => return,
                TokenKind::Punctuation(b')' | b'}' | b']') => depth -= 1,
                TokenKind::Punctuation(b',') if depth == 0 => expects_name = true,
                TokenKind::Identifier if depth == 0 && expects_name => {
                    let mut symbol = self.symbol(token, SymbolKind::Enumerator);
                    symbol.flags = DEFINITION;
                    symbol.type_name = enum_name.to_string();
                    self.qualify(&mut symbol, qualifier);
                    if is_scoped {
                        self.qualify(&mut symbol, enum_name);
                    }
                    self.output.symbols.push(symbol);
                    expects_name = false;
                }
                _ => {}
            }
        }
    }

    fn symbol(&self, token: Token, kind: SymbolKind) -> Symbol {
        Symbol {
            name: self.text(token).to_string(),
            container: self.container.clone(),
            type_name: String::new(),
            kind,
            flags: 0,
            line: token.line,
            column: column_at(self.source, token.start),
            min_arguments: 0,
            max_arguments: 0,
        }
    }

    /// Handles a declaration that ended with `;`, or a run of macros without one.
    fn finish_statement(&mut self) {
        let statement = std::mem::take(&mut self.statement);
        if statement.is_empty() {
            return;
        }
        for (name, arguments) in self.decorating_macros(&statement) {
            self.declare_from_macro(name, &arguments);
        }
        let (rest, template) = self.strip_decorations(&statement);
        let Some(first) = rest.first().copied() else {
            return;
        };
        if let Some(closed) = self.closed_type.take() {
            if closed.name.is_empty()
                && closed.is_typedef
                && !closed.members.is_empty()
                && let Some(name) = rest.first().filter(|token| token.is_identifier())
            {
                // `typedef struct { … } Name;` names the type after its members.
                let mut symbol = self.symbol(*name, SymbolKind::Struct);
                symbol.flags = DEFINITION;
                let container = self.container.clone();
                for member in &mut self.output.symbols[closed.members] {
                    if member.container == container && member.kind != SymbolKind::Macro {
                        if !member.container.is_empty() {
                            member.container.push_str("::");
                        }
                        member.container.push_str(&symbol.name);
                    }
                }
                self.output.symbols.push(symbol);
                return;
            }
            // `struct FPair { … } First, Second;`
            for token in rest.iter().filter(|token| token.is_identifier()) {
                let kind = match (closed.is_typedef, self.in_class()) {
                    (true, _) => SymbolKind::Alias,
                    (false, true) => SymbolKind::Field,
                    (false, false) => SymbolKind::Variable,
                };
                let mut symbol = self.symbol(*token, kind);
                symbol.flags = DEFINITION;
                symbol.type_name = closed.name.clone();
                self.output.symbols.push(symbol);
            }
            return;
        }
        match self.text(first) {
            "using" => {
                if let (Some(name), Some(equals)) = (rest.get(1), rest.get(2))
                    && name.is_identifier()
                    && equals.is(b'=')
                {
                    let mut symbol = self.symbol(*name, SymbolKind::Alias);
                    symbol.flags = DEFINITION;
                    symbol.type_name = format!("{template}{}", self.type_text(&rest[3..]));
                    self.output.symbols.push(symbol);
                }
                return;
            }
            "typedef" => return self.declare_typedef(&rest[1..]),
            "friend" | "static_assert" | "namespace" | "return" => return,
            _ => {}
        }
        let mut rest = rest;
        if matches!(self.text(first), "class" | "struct" | "union" | "enum") {
            // `class UWorld;` only names the type, `class UWorld* World;` uses it.
            if self.type_head(rest).is_some() {
                return;
            }
            rest = &rest[1..];
        }
        if let Some(function) = self.function(rest) {
            self.declare_function(rest, &function, &template, false);
        } else {
            self.declare_variables(rest);
        }
    }

    fn declare_typedef(&mut self, statement: &[Token]) {
        let pointer = statement
            .windows(4)
            .find(|window| {
                window[0].is(b'(')
                    && window[1].is(b'*')
                    && window[2].is_identifier()
                    && window[3].is(b')')
            })
            .map(|window| window[2]);
        let name = pointer.or_else(|| {
            let end = statement
                .iter()
                .position(|token| token.is(b'['))
                .unwrap_or(statement.len());
            statement[..end]
                .iter()
                .rfind(|token| token.is_identifier())
                .copied()
        });
        let Some(name) = name else {
            return;
        };
        let end = statement
            .iter()
            .position(|token| token.start == name.start)
            .unwrap_or(0);
        let mut symbol = self.symbol(name, SymbolKind::Alias);
        symbol.flags = DEFINITION;
        if pointer.is_none() {
            symbol.type_name = self.type_text(&statement[..end]);
        }
        self.output.symbols.push(symbol);
    }

    fn declare_variables(&mut self, statement: &[Token]) {
        let is_static = statement.iter().any(|token| self.text(*token) == "static");
        let is_extern = statement
            .first()
            .is_some_and(|token| self.text(*token) == "extern");
        let in_class = self.in_class();
        let mut type_name = String::new();
        let mut index = 0;
        let mut is_first = true;
        while index < statement.len() {
            // One declarator: everything to the next `,` outside brackets.
            let mut end = index;
            let mut name_end = None;
            while end < statement.len() && !statement[end].is(b',') {
                match statement[end].kind {
                    TokenKind::Punctuation(b'(' | b'[') => {
                        name_end.get_or_insert(end);
                        end = matching_bracket(statement, end);
                    }
                    TokenKind::Punctuation(b'<') if name_end.is_none() => {
                        end = matching_angle(statement, end).unwrap_or(end);
                    }
                    TokenKind::Punctuation(b':' | b'=') => {
                        name_end.get_or_insert(end);
                    }
                    _ => {}
                }
                end += 1;
            }
            let end = end.min(statement.len());
            let mut name_end = name_end.unwrap_or(end);
            // `void (*Callback)(int32);`
            if statement.get(name_end).is_some_and(|token| token.is(b'('))
                && statement
                    .get(name_end + 1)
                    .is_some_and(|token| token.is(b'*'))
            {
                name_end = statement[name_end..end]
                    .iter()
                    .position(|token| token.is(b')'))
                    .map_or(name_end, |length| name_end + length);
            } else {
                // `int32 Value ALIGNMENT_MACRO;`
                while name_end > index + 2
                    && is_macro_name(self.text(statement[name_end - 1]))
                    && statement[name_end - 2].is_identifier()
                    && !is_type_word(self.text(statement[name_end - 2]))
                    && statement.get(name_end - 3).is_some_and(|token| {
                        token.is_identifier() || token.is(b'*') || token.is(b'>')
                    })
                {
                    name_end -= 1;
                }
            }
            let Some(name) = name_end
                .checked_sub(1)
                .and_then(|last| statement.get(last))
                .filter(|token| token.is_identifier())
                .copied()
            else {
                return;
            };
            let name_start = name_end - 1;
            let (qualifier, type_end) = self.qualifier_before(statement, name_start);
            if is_first {
                type_name = self.type_text(statement.get(index..type_end).unwrap_or(&[]));
                if type_name.is_empty() || is_keyword(self.text(name).as_bytes()) {
                    return;
                }
                is_first = false;
            }
            let kind = if in_class || !qualifier.is_empty() {
                SymbolKind::Field
            } else {
                SymbolKind::Variable
            };
            let mut symbol = self.symbol(name, kind);
            symbol.type_name = type_name.clone();
            if !(is_extern || (in_class && is_static)) {
                symbol.flags = DEFINITION;
            }
            self.qualify(&mut symbol, &qualifier);
            self.output.symbols.push(symbol);
            index = end + 1;
        }
    }

    /// Reads `A::B<C>::` backwards from a name. Returns the path without
    /// template arguments, and where it starts.
    fn qualifier_before(&self, statement: &[Token], name: usize) -> (String, usize) {
        let mut parts = Vec::new();
        let mut start = name;
        while start >= 2 && statement[start - 1].kind == TokenKind::PathSeparator {
            let mut end = start - 2;
            if statement[end].is(b'>') {
                match matching_angle_backwards(statement, end) {
                    Some(open) if open > 0 => end = open - 1,
                    _ => break,
                }
            }
            if !statement[end].is_identifier() {
                break;
            }
            parts.push(self.text(statement[end]));
            start = end;
        }
        parts.reverse();
        (parts.join("::"), start)
    }

    fn declare_function(
        &mut self,
        statement: &[Token],
        function: &Function,
        template: &str,
        has_body: bool,
    ) -> String {
        let (qualifier, type_end) = self.qualifier_before(statement, function.name_start);
        let in_class = self.in_class();
        let name_token = statement[function.name_start];
        let kind = if in_class || !qualifier.is_empty() {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        let mut symbol = self.symbol(name_token, kind);
        symbol.name = function.name.clone();
        let after = statement.get(function.close + 1..).unwrap_or(&[]);
        symbol.type_name = match after
            .iter()
            .position(|token| token.kind == TokenKind::Arrow)
        {
            Some(arrow) => self.type_text(&after[arrow + 1..]),
            None => self.type_text(&statement[..type_end]),
        };
        let is_constructor = !in_class || !self.container.ends_with(symbol.name.as_str());
        if symbol.type_name.is_empty()
            && !has_body
            && is_constructor
            && !symbol.name.starts_with(['~', 'o'])
        {
            // A macro call such as `ensure(x);`, or one this does not know.
            return String::new();
        }
        symbol.type_name.insert_str(0, template);
        let is_defaulted = after.windows(2).any(|pair| {
            pair[0].is(b'=')
                && matches!(
                    self.source.get(pair[1].start),
                    Some(b'd' /* default, delete */)
                )
        });
        if has_body || is_defaulted {
            symbol.flags |= DEFINITION;
        }
        if statement[..type_end]
            .iter()
            .any(|token| self.text(*token) == "virtual")
            || after
                .iter()
                .any(|token| matches!(self.text(*token), "override" | "final"))
        {
            symbol.flags |= VIRTUAL;
        }
        (symbol.min_arguments, symbol.max_arguments) =
            self.parameter_count(&statement[function.open + 1..function.close]);
        self.qualify(&mut symbol, &qualifier);
        let container = symbol.container.clone();
        self.output.symbols.push(symbol);
        container
    }

    fn parameter_count(&self, parameters: &[Token]) -> (u8, u8) {
        if parameters.is_empty() || (parameters.len() == 1 && self.text(parameters[0]) == "void") {
            return (0, 0);
        }
        let mut total: u8 = 0;
        let mut defaulted: u8 = 0;
        let mut is_variadic = false;
        for parameter in split_arguments(parameters) {
            total = total.saturating_add(1);
            if parameter.iter().any(|token| token.is(b'=')) {
                defaulted = defaulted.saturating_add(1);
            }
            if parameter.iter().filter(|token| token.is(b'.')).count() >= 3 {
                is_variadic = true;
                defaulted = defaulted.saturating_add(1);
            }
        }
        let max = if is_variadic { u8::MAX } else { total };
        (total.saturating_sub(defaulted), max)
    }

    /// Finds the name and parameters if this declares a function.
    fn function(&self, statement: &[Token]) -> Option<Function> {
        let mut index = 0;
        while index < statement.len() {
            let token = statement[index];
            match token.kind {
                TokenKind::Punctuation(b'=') => return None,
                TokenKind::Punctuation(b'<') => {
                    index = matching_angle(statement, index).unwrap_or(index) + 1;
                    continue;
                }
                TokenKind::Punctuation(b'[') => {
                    index = matching_bracket(statement, index) + 1;
                    continue;
                }
                TokenKind::Identifier if self.text(token) == "operator" => {
                    return self.operator(statement, index);
                }
                TokenKind::Punctuation(b'(') => {
                    let close = matching_bracket(statement, index);
                    if close >= statement.len() {
                        return None;
                    }
                    let mut name = index.checked_sub(1)?;
                    if statement[name].is(b'>') {
                        name = matching_angle_backwards(statement, name)?.checked_sub(1)?;
                    }
                    let name_token = statement[name];
                    if !name_token.is_identifier() {
                        return None;
                    }
                    let text = self.text(name_token);
                    let next = statement.get(close + 1);
                    let next_text = next.map_or("", |token| self.text(*token));
                    let is_decoration = matches!(
                        text,
                        "alignas"
                            | "decltype"
                            | "explicit"
                            | "requires"
                            | "noexcept"
                            | "__declspec"
                            | "__attribute__"
                    ) || (is_macro_name(text)
                        && next.is_some_and(|token| token.is_identifier())
                        && !matches!(
                            next_text,
                            "const" | "override" | "final" | "noexcept" | "volatile" | "requires"
                        )
                        && !is_macro_name(next_text));
                    if is_decoration {
                        index = close + 1;
                        continue;
                    }
                    let first = statement[index + 1];
                    // `void (*Callback)(int32)`
                    if first.is(b'*') || is_keyword(text.as_bytes()) {
                        return None;
                    }
                    // `FAutoConsoleVariable CVar(TEXT("r.Foo"), 1);`
                    if !self.in_class()
                        && (matches!(first.kind, TokenKind::String | TokenKind::Number)
                            || matches!(self.text(first), "TEXT" | "true" | "false" | "nullptr"))
                    {
                        return None;
                    }
                    let is_destructor = name > 0 && statement[name - 1].is(b'~');
                    return Some(Function {
                        name: format!("{}{text}", if is_destructor { "~" } else { "" }),
                        name_start: if is_destructor { name - 1 } else { name },
                        open: index,
                        close,
                    });
                }
                _ => {}
            }
            index += 1;
        }
        None
    }

    fn operator(&self, statement: &[Token], operator: usize) -> Option<Function> {
        let mut open = statement[operator..]
            .iter()
            .position(|token| token.is(b'('))?
            + operator;
        // `operator()(…)`
        if open == operator + 1 && statement.get(open + 1).is_some_and(|token| token.is(b')')) {
            open += 2;
            if !statement.get(open).is_some_and(|token| token.is(b'(')) {
                return None;
            }
        }
        let close = matching_bracket(statement, open);
        if close >= statement.len() {
            return None;
        }
        let symbol: String = statement[operator + 1..open]
            .iter()
            .map(|token| self.text(*token))
            .collect();
        let separator = if symbol.starts_with(|c: char| c.is_alphabetic()) {
            " "
        } else {
            ""
        };
        Some(Function {
            name: format!("operator{separator}{symbol}"),
            name_start: operator,
            open,
            close,
        })
    }

    /// Reads `class ENGINE_API AActor final : public UObject`.
    fn type_head(&self, statement: &[Token]) -> Option<TypeHead> {
        let mut index = 0;
        let mut is_typedef = false;
        while let Some(token) = statement.get(index) {
            match self.text(*token) {
                "typedef" => is_typedef = true,
                "static" | "const" | "extern" | "inline" | "constexpr" => {}
                _ => break,
            }
            index += 1;
        }
        let kind = match self.text(*statement.get(index)?) {
            "class" => SymbolKind::Class,
            "struct" => SymbolKind::Struct,
            "union" => SymbolKind::Union,
            "enum" => SymbolKind::Enum,
            _ => return None,
        };
        index += 1;
        let mut head = TypeHead {
            kind,
            name: None,
            qualifier: String::new(),
            bases: String::new(),
            is_specialization: false,
            is_typedef,
            is_scoped: false,
        };
        let mut name_index = None;
        while let Some(token) = statement.get(index) {
            match token.kind {
                TokenKind::Identifier => {
                    let text = self.text(*token);
                    if text == "class" || text == "struct" {
                        head.is_scoped = true;
                    } else if text == "final" {
                    } else if statement.get(index + 1).is_some_and(|next| next.is(b'(')) {
                        let close = matching_bracket(statement, index + 1);
                        // `struct FHit GetHit()` returns a struct.
                        if !statement
                            .get(close + 1)
                            .is_some_and(|next| next.is_identifier() || next.is(b'['))
                        {
                            return None;
                        }
                        index = close;
                    } else {
                        name_index = Some(index);
                    }
                }
                TokenKind::PathSeparator => {}
                TokenKind::Punctuation(b'[') => index = matching_bracket(statement, index),
                TokenKind::Punctuation(b'<') => {
                    index = matching_angle(statement, index)?;
                    // Not for `TOuter<T>::FInner`.
                    head.is_specialization = !statement
                        .get(index + 1)
                        .is_some_and(|next| next.kind == TokenKind::PathSeparator);
                }
                TokenKind::Punctuation(b':') => {
                    head.bases = self.bases(&statement[index + 1..]);
                    break;
                }
                _ => return None,
            }
            index += 1;
        }
        if let Some(name_index) = name_index {
            head.name = Some(statement[name_index]);
            head.qualifier = self.qualifier_before(statement, name_index).0;
        }
        Some(head)
    }

    fn bases(&self, tokens: &[Token]) -> String {
        split_arguments(tokens)
            .into_iter()
            .map(|base| self.type_text(base))
            .filter(|base| !base.is_empty())
            .collect::<Vec<_>>()
            .join(",")
    }

    /// A type without what does not matter for finding its members:
    /// `const TArray<class UFoo*>&` becomes `TArray<UFoo>`.
    fn type_text(&self, tokens: &[Token]) -> String {
        type_text(self.source, tokens)
    }

    /// Splits off macros, attributes and `template <…>` before a declaration.
    /// Returns the rest and the template's parameter names as `<A,B>`.
    fn strip_decorations<'t>(&self, statement: &'t [Token]) -> (&'t [Token], String) {
        let mut rest = statement;
        let mut template = String::new();
        while let Some(first) = rest.first() {
            if first.is(b'[') && rest.get(1).is_some_and(|token| token.is(b'[')) {
                rest = after(rest, matching_bracket(rest, 0));
                continue;
            }
            if !first.is_identifier() {
                break;
            }
            let text = self.text(*first);
            let second = rest.get(1);
            if text == "template" {
                let Some(close) = second
                    .filter(|token| token.is(b'<'))
                    .and_then(|_| matching_angle(rest, 1))
                else {
                    // An explicit instantiation declares nothing new.
                    return (&[], template);
                };
                template = self.template_parameters(&rest[2..close]);
                rest = after(rest, close);
                continue;
            }
            if text == "requires" {
                rest = self.after_constraint(rest);
                continue;
            }
            if text == "extern" && second.is_some_and(|token| token.kind == TokenKind::String) {
                if rest.len() == 2 {
                    break;
                }
                rest = &rest[2..];
                continue;
            }
            if !is_macro_name(text) {
                break;
            }
            if second.is_some_and(|token| token.is(b'(')) {
                let close = matching_bracket(rest, 1);
                match rest.get(close + 1) {
                    Some(next) if next.is_identifier() || next.is(b'[') || next.is(b'~') => {
                        rest = after(rest, close);
                    }
                    None if !self.is_constructor_name(text) => return (&[], template),
                    _ => break,
                }
            } else if second.is_some_and(|token| {
                (token.is_identifier() && !is_only_name(rest)) || token.is(b'[') || token.is(b'~')
            }) {
                rest = &rest[1..];
            } else {
                break;
            }
        }
        (rest, template)
    }

    fn is_constructor_name(&self, name: &str) -> bool {
        self.scopes.last().is_some_and(|scope| scope.name == name)
    }

    /// `requires A<T> && (B<T> || C)`
    fn after_constraint<'t>(&self, statement: &'t [Token]) -> &'t [Token] {
        let mut index = 1;
        loop {
            while statement.get(index).is_some_and(|token| token.is(b'!')) {
                index += 1;
            }
            match statement.get(index) {
                Some(token) if token.is(b'(') => index = matching_bracket(statement, index) + 1,
                Some(token) if token.is_identifier() => {
                    index += 1;
                    while let Some(token) = statement.get(index) {
                        if token.is(b'<') {
                            index = matching_angle(statement, index).unwrap_or(index) + 1;
                        } else if token.kind == TokenKind::PathSeparator {
                            index += 2;
                        } else {
                            break;
                        }
                    }
                }
                _ => {}
            }
            match statement.get(index).map(|token| self.text(*token)) {
                Some("||") => index += 1,
                Some("&") => index += 2,
                _ => return statement.get(index..).unwrap_or(&[]),
            }
        }
    }

    fn template_parameters(&self, tokens: &[Token]) -> String {
        let names: Vec<&str> = split_arguments(tokens)
            .into_iter()
            .filter_map(|parameter| {
                let end = parameter
                    .iter()
                    .position(|token| token.is(b'='))
                    .unwrap_or(parameter.len());
                parameter[..end]
                    .iter()
                    .rfind(|token| token.is_identifier())
                    .map(|token| self.text(*token))
            })
            .collect();
        format!("<{}>", names.join(","))
    }

    /// The macro calls in front of a declaration, or standing alone.
    fn decorating_macros(&self, statement: &[Token]) -> Vec<MacroCall> {
        let mut macros = Vec::new();
        let mut index = 0;
        while let (Some(name), Some(open)) = (statement.get(index), statement.get(index + 1)) {
            if name.is_identifier() && open.is_identifier() && is_macro_name(self.text(*name)) {
                index += 1;
                continue;
            }
            if !name.is_identifier() || !open.is(b'(') || !is_macro_name(self.text(*name)) {
                break;
            }
            let close = matching_bracket(statement, index + 1);
            let arguments = split_arguments(
                statement
                    .get(index + 2..close.min(statement.len()))
                    .unwrap_or(&[]),
            )
            .into_iter()
            .filter_map(|argument| Some((*argument.first()?, *argument.last()?)))
            .collect();
            macros.push((*name, arguments));
            index = close + 1;
        }
        macros
    }

    /// Reads the names out of Unreal macros that declare something.
    fn declare_from_macro(&mut self, macro_name: Token, arguments: &[(Token, Token)]) {
        let macro_name = self.text(macro_name);
        let (index, kind, flags, type_index) = if macro_name.contains("DELEGATE")
            && macro_name.starts_with("DECLARE_")
        {
            let index = usize::from(macro_name.contains("_RetVal"));
            (index, SymbolKind::Alias, DEFINITION, None)
        } else if macro_name.starts_with("DECLARE_EVENT") {
            (1, SymbolKind::Alias, DEFINITION, None)
        } else if macro_name.starts_with("DECLARE_LOG_CATEGORY")
            || macro_name.starts_with("UE_DECLARE_GAMEPLAY_TAG")
        {
            (0, SymbolKind::Variable, 0, None)
        } else if macro_name.starts_with("DEFINE_LOG_CATEGORY")
            || macro_name.starts_with("UE_DEFINE_GAMEPLAY_TAG")
        {
            (0, SymbolKind::Variable, DEFINITION, None)
        } else if macro_name.starts_with("DECLARE_")
            && (macro_name.contains("_STAT") || macro_name == "DECLARE_STATS_GROUP")
        {
            (1, SymbolKind::Variable, DEFINITION, None)
        } else if macro_name.starts_with("SLATE_")
            && matches!(
                macro_name,
                "SLATE_ARGUMENT"
                    | "SLATE_ARGUMENT_DEFAULT"
                    | "SLATE_ATTRIBUTE"
                    | "SLATE_EVENT"
                    | "SLATE_NAMED_SLOT"
                    | "SLATE_STYLE_ARGUMENT"
            )
        {
            (1, SymbolKind::Method, DEFINITION, Some(0))
        } else if macro_name.starts_with("BEGIN_") && macro_name.ends_with("PARAMETER_STRUCT") {
            (0, SymbolKind::Struct, DEFINITION, None)
        } else if macro_name.starts_with("SHADER_PARAMETER") {
            (1, SymbolKind::Field, DEFINITION, Some(0))
        } else if matches!(macro_name, "DEFINE_FUNCTION" | "DECLARE_FUNCTION") {
            let flags = if macro_name == "DEFINE_FUNCTION" {
                DEFINITION
            } else {
                0
            };
            (0, SymbolKind::Method, flags, None)
        } else if macro_name.starts_with("IMPLEMENT_") && macro_name.contains("AUTOMATION_TEST") {
            (0, SymbolKind::Class, DEFINITION, None)
        } else if macro_name.starts_with("ATTRIBUTE_ACCESSORS") {
            return self.declare_attribute_accessors(arguments);
        } else {
            return;
        };
        let Some((_, name)) = arguments
            .get(index)
            .filter(|(_, name)| name.is_identifier())
            .copied()
        else {
            return;
        };
        let mut symbol = self.symbol(name, kind);
        symbol.flags = flags;
        symbol.max_arguments = u8::MAX;
        if macro_name.starts_with("SLATE_") {
            symbol.container.push_str("::FArguments");
        }
        if let Some((start, end)) = type_index.and_then(|index| arguments.get(index)) {
            let mut tokens: Vec<Token> = Vec::new();
            let lexer = Lexer::new(&self.source[start.start..end.end]);
            tokens.extend(lexer);
            symbol.type_name = type_text(&self.source[start.start..end.end], &tokens);
        }
        self.output.symbols.push(symbol);
    }

    /// `ATTRIBUTE_ACCESSORS(UHealthSet, Health)`, which Unreal's own samples define.
    fn declare_attribute_accessors(&mut self, arguments: &[(Token, Token)]) {
        let Some((_, property)) = arguments.get(1).copied() else {
            return;
        };
        let name = self.text(property);
        for (accessor, type_name, count) in [
            (format!("Get{name}Attribute"), "FGameplayAttribute", 0),
            (format!("Get{name}"), "float", 0),
            (format!("Set{name}"), "void", 1),
            (format!("Init{name}"), "void", 1),
        ] {
            self.output
                .identifiers
                .push(identifier_hash(accessor.as_bytes()));
            let mut symbol = self.symbol(property, SymbolKind::Method);
            symbol.name = accessor;
            symbol.type_name = type_name.to_string();
            symbol.flags = DEFINITION;
            symbol.min_arguments = count;
            symbol.max_arguments = count;
            self.output.symbols.push(symbol);
        }
    }
}

struct Function {
    name: String,
    name_start: usize,
    open: usize,
    close: usize,
}

struct TypeHead {
    kind: SymbolKind,
    name: Option<Token>,
    qualifier: String,
    bases: String,
    is_specialization: bool,
    is_typedef: bool,
    /// `enum class`
    is_scoped: bool,
}

fn after(tokens: &[Token], index: usize) -> &[Token] {
    tokens.get(index + 1..).unwrap_or(&[])
}

/// `HRESULT Value`: the first word is the type, not a decoration.
fn is_only_name(statement: &[Token]) -> bool {
    statement.len() == 2
        || statement
            .get(2)
            .is_some_and(|token| matches!(token.kind, TokenKind::Punctuation(b'=' | b'[' | b':')))
}

pub fn type_text(source: &[u8], tokens: &[Token]) -> String {
    let mut text = String::new();
    let mut previous_is_word = false;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        index += 1;
        match token.kind {
            TokenKind::Identifier => {
                let word = token.text(source);
                if is_type_decoration(word) {
                    if tokens.get(index).is_some_and(|next| next.is(b'(')) {
                        index = matching_bracket(tokens, index) + 1;
                    }
                    continue;
                }
                if previous_is_word {
                    // `unsigned int`, or `ENGINE_API` that got here: the last word counts.
                    let start = text
                        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
                        .map_or(0, |index| index + 1);
                    text.truncate(start);
                }
                text.push_str(word);
                previous_is_word = true;
                continue;
            }
            TokenKind::Number => text.push_str(token.text(source)),
            TokenKind::PathSeparator => {
                if !text.is_empty() {
                    text.push_str("::");
                }
            }
            TokenKind::Punctuation(byte @ (b'<' | b'>' | b',')) => text.push(byte as char),
            TokenKind::Punctuation(b'(' | b'[') => {
                index = matching_bracket(tokens, index - 1) + 1;
            }
            _ => continue,
        }
        previous_is_word = false;
    }
    text
}

fn is_type_decoration(word: &str) -> bool {
    matches!(
        word,
        "const"
            | "volatile"
            | "static"
            | "virtual"
            | "inline"
            | "explicit"
            | "constexpr"
            | "consteval"
            | "constinit"
            | "mutable"
            | "extern"
            | "friend"
            | "class"
            | "struct"
            | "enum"
            | "union"
            | "typename"
            | "public"
            | "private"
            | "protected"
            | "thread_local"
            | "register"
            | "template"
            | "FORCEINLINE"
            | "FORCENOINLINE"
            | "FORCEINLINE_DEBUGGABLE"
            | "alignas"
            | "UPARAM"
    ) || word.ends_with("_API")
}

fn is_type_word(word: &str) -> bool {
    is_type_decoration(word)
        || matches!(
            word,
            "int" | "bool" | "char" | "float" | "double" | "unsigned" | "signed" | "long" | "short"
        )
}

/// `UCLASS`, `ENGINE_API`, `UE_DEPRECATED` and `DECLARE_DELEGATE_OneParam`.
pub fn is_macro_name(name: &str) -> bool {
    let prefix = name.split('_').next().unwrap_or(name);
    let is_upper = |text: &str| {
        text.starts_with(|c: char| c.is_ascii_uppercase())
            && text
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    };
    if name.len() >= 3 && is_upper(name) {
        return true;
    }
    name.len() > prefix.len() && (prefix.len() >= 3 || prefix == "UE") && is_upper(prefix)
}

pub fn is_keyword(word: &[u8]) -> bool {
    if word.len() > 16 || !word[0].is_ascii_lowercase() {
        return false;
    }
    matches!(
        word,
        b"alignas"
            | b"auto"
            | b"bool"
            | b"break"
            | b"case"
            | b"catch"
            | b"char"
            | b"class"
            | b"const"
            | b"const_cast"
            | b"constexpr"
            | b"continue"
            | b"decltype"
            | b"default"
            | b"delete"
            | b"do"
            | b"double"
            | b"dynamic_cast"
            | b"else"
            | b"enum"
            | b"explicit"
            | b"extern"
            | b"false"
            | b"float"
            | b"for"
            | b"friend"
            | b"goto"
            | b"if"
            | b"inline"
            | b"int"
            | b"long"
            | b"mutable"
            | b"namespace"
            | b"new"
            | b"noexcept"
            | b"nullptr"
            | b"operator"
            | b"private"
            | b"protected"
            | b"public"
            | b"reinterpret_cast"
            | b"return"
            | b"short"
            | b"signed"
            | b"sizeof"
            | b"static"
            | b"static_assert"
            | b"static_cast"
            | b"struct"
            | b"switch"
            | b"template"
            | b"this"
            | b"throw"
            | b"true"
            | b"try"
            | b"typedef"
            | b"typename"
            | b"union"
            | b"unsigned"
            | b"using"
            | b"virtual"
            | b"void"
            | b"volatile"
            | b"while"
    )
}

/// Index of the bracket that closes the one at `open`, or the length.
pub fn matching_bracket(tokens: &[Token], open: usize) -> usize {
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        match token.kind {
            TokenKind::Punctuation(b'(' | b'[' | b'{') => depth += 1,
            TokenKind::Punctuation(b')' | b']' | b'}') => {
                depth -= 1;
                if depth == 0 {
                    return index;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// Index of the `>` that closes the `<` at `open`, if it is a template list.
pub fn matching_angle(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0;
    let mut index = open;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::Punctuation(b'<') => depth += 1,
            TokenKind::Punctuation(b'>') => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            TokenKind::Punctuation(b'(' | b'[' | b'{') => {
                index = matching_bracket(tokens, index);
            }
            TokenKind::Punctuation(b';' | b')' | b'}' | b']') => return None,
            _ => {}
        }
        index += 1;
    }
    None
}

pub fn matching_angle_backwards(tokens: &[Token], close: usize) -> Option<usize> {
    let mut depth = 0;
    let mut index = close;
    loop {
        match tokens.get(index)?.kind {
            TokenKind::Punctuation(b'>') => depth += 1,
            TokenKind::Punctuation(b'<') => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            TokenKind::Punctuation(b')' | b']' | b'}') => {
                index = matching_bracket_backwards(tokens, index)?;
            }
            TokenKind::Punctuation(b';' | b'(' | b'{' | b'[') => return None,
            _ => {}
        }
        index = index.checked_sub(1)?;
    }
}

pub fn matching_bracket_backwards(tokens: &[Token], close: usize) -> Option<usize> {
    let mut depth = 0;
    let mut index = close;
    loop {
        match tokens.get(index)?.kind {
            TokenKind::Punctuation(b')' | b']' | b'}') => depth += 1,
            TokenKind::Punctuation(b'(' | b'[' | b'{') => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index = index.checked_sub(1)?;
    }
}

/// Splits at the commas outside brackets and template lists.
pub fn split_arguments(tokens: &[Token]) -> Vec<&[Token]> {
    let mut arguments = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        match token.kind {
            TokenKind::Punctuation(b'(' | b'[' | b'{') => index = matching_bracket(tokens, index),
            TokenKind::Punctuation(b'<') => {
                index = matching_angle(tokens, index).unwrap_or(index);
            }
            TokenKind::Punctuation(b',') => {
                arguments.push(&tokens[start..index]);
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    if start < tokens.len() {
        arguments.push(&tokens[start..]);
    }
    arguments
}

#[cfg(test)]
mod tests {
    use super::*;

    fn describe(source: &str) -> Vec<String> {
        scan(source.as_bytes())
            .symbols
            .iter()
            .map(|symbol| {
                let path = if symbol.container.is_empty() {
                    symbol.name.clone()
                } else {
                    format!("{}::{}", symbol.container, symbol.name)
                };
                let definition = if symbol.flags & DEFINITION == 0 {
                    ""
                } else {
                    "="
                };
                format!("{:?}{definition} {path}: {}", symbol.kind, symbol.type_name)
            })
            .collect()
    }

    #[test]
    fn reads_an_unreal_class() {
        assert_eq!(
            describe(
                r#"
                #pragma once
                DECLARE_DYNAMIC_MULTICAST_DELEGATE_TwoParams(FOnFired, AGun*, Gun, int32, Rounds);
                class UWorld;
                /** A gun. */
                UCLASS(Blueprintable, meta = (DisplayName = "Gun {"))
                class SHOOTER_API AGun final : public AActor, public IUsable
                {
                    GENERATED_BODY()
                public:
                    AGun(const FObjectInitializer& Initializer = FObjectInitializer::Get());
                    UFUNCTION(Server, Reliable)
                    void Fire(int32 Rounds, TMap<FName, int32> Tags = {});
                    UE_DEPRECATED(5.1, "Use Fire")
                    virtual bool CanFire() const override { return Ammo > 0; }
                    UPROPERTY(EditAnywhere)
                    TObjectPtr<class USkeletalMeshComponent> Mesh = nullptr;
                    UPROPERTY() uint8 bJammed : 1;
                protected:
                    int32 Ammo, *Spare;
                };
                "#
            ),
            [
                "Alias= FOnFired: ",
                "Class= AGun: AActor,IUsable",
                "Method AGun::AGun: ",
                "Method AGun::Fire: void",
                "Method= AGun::CanFire: bool",
                "Field= AGun::Mesh: TObjectPtr<USkeletalMeshComponent>",
                "Field= AGun::bJammed: uint8",
                "Field= AGun::Ammo: int32",
                "Field= AGun::Spare: int32",
            ]
        );
    }

    #[test]
    fn reads_definitions_outside_classes() {
        let source = r#"
            DEFINE_LOG_CATEGORY(LogGun);
            static TAutoConsoleVariable<int32> CVarGun(TEXT("gun.Count"), 1, TEXT("Guns"));
            namespace UE::Guns
            {
                enum class EMode : uint8 { Single UMETA(DisplayName = "One"), Burst = 3 };
                enum { MaxGuns = 4 };
            }
            AGun::AGun(const FObjectInitializer& Initializer)
                : Super(Initializer), Mesh{nullptr}
            {
            }
            template <typename T, int32 N = 4>
            const TArray<T>& TPool<T, N>::Items() const { return Values; }
            bool operator==(const FGun& Left, const FGun& Right) { return true; }
        "#;
        assert_eq!(
            describe(source),
            [
                "Variable= LogGun: ",
                "Variable= CVarGun: TAutoConsoleVariable<int32>",
                "Enum= UE::Guns::EMode: uint8",
                "Enumerator= UE::Guns::EMode::Single: EMode",
                "Enumerator= UE::Guns::EMode::Burst: EMode",
                "Enumerator= UE::Guns::MaxGuns: ",
                "Method= AGun::AGun: ",
                "Method= TPool::Items: <T,N>TArray<T>",
                "Function= operator==: bool",
            ]
        );
        let symbols = scan(source.as_bytes()).symbols;
        assert_eq!((symbols[8].min_arguments, symbols[8].max_arguments), (2, 2));
    }

    #[test]
    fn survives_unbalanced_preprocessor_branches() {
        assert_eq!(
            describe(
                "
                #if WITH_EDITOR
                void Run(int32 A) {
                #else
                void Run() {
                #endif
                    if (A) { }
                }
                #if 0
                }}}
                #endif
                int32 After;
                "
            ),
            ["Function= Run: void", "Variable= After: int32"]
        );
    }

    #[test]
    fn reads_names_out_of_macros() {
        assert_eq!(
            describe(
                "
                #define GUNS_API DLLEXPORT
                struct FHealthSet
                {
                    ATTRIBUTE_ACCESSORS(FHealthSet, Health);
                };
                class SGun : public SCompoundWidget
                {
                    SLATE_BEGIN_ARGS(SGun) : _Count(1) {}
                        SLATE_ARGUMENT(int32, Count)
                        SLATE_EVENT(FOnClicked, OnFire)
                    SLATE_END_ARGS()
                    void Construct(const FArguments& InArgs);
                };
                "
            ),
            [
                "Macro= GUNS_API: DLLEXPORT",
                "Struct= FHealthSet: ",
                "Method= FHealthSet::GetHealthAttribute: FGameplayAttribute",
                "Method= FHealthSet::GetHealth: float",
                "Method= FHealthSet::SetHealth: void",
                "Method= FHealthSet::InitHealth: void",
                "Class= SGun: SCompoundWidget",
                "Method= SGun::FArguments::Count: int32",
                "Method= SGun::FArguments::OnFire: FOnClicked",
                "Method SGun::Construct: void",
            ]
        );
    }

    #[test]
    fn never_panics_on_truncated_code() {
        let source = include_str!("scanner.rs").as_bytes();
        for end in (0..source.len()).step_by(997) {
            scan(&source[end..]);
        }
        let source = b"template <class T> struct A<T*> : B<T> { void (*F)(int); int x[3], y{1}; } z;             #define X(a) a \\\n b\nenum class E : int { A = f(1, 2), B }; auto G() -> int { return R\"x(})x\"; }";
        for end in 0..source.len() {
            scan(&source[..end]);
            scan(&source[end..]);
        }
    }
}
