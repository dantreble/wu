//! Shader code, in Unreal's `.usf` and `.ush` files. It is close enough to C++
//! for the same scanner and resolver once the syntax C++ lacks is blanked out.
//! Unlike C++, unrelated shaders reuse the same global names, so a name is
//! looked up in the files that the current one includes.

use super::resolver::{Document, Resolver, Target};
use super::scanner::{FileSymbols, Token, TokenKind, identifier_hash, scan, tokenize};
use super::{
    CodeIndex, Found, Index, Reference, file_key, list_files, normalize, read_source, reference,
    store::FileStamp,
};
use crate::files::parallel_map;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const EXTENSIONS: &[&str] = &["usf", "ush", "hlsl", "hlsli"];

/// Attributes that can follow `)`, where `[` otherwise starts an index.
const STATEMENT_ATTRIBUTES: &[&str] = &[
    "allow_uav_condition",
    "branch",
    "call",
    "fastopt",
    "flatten",
    "forcecase",
    "loop",
    "unroll",
];
/// Words in front of a type that say nothing about what is declared.
const MODIFIERS: &[&str] = &[
    "centroid",
    "column_major",
    "globallycoherent",
    "groupshared",
    "in",
    "indices",
    "inout",
    "line",
    "lineadj",
    "linear",
    "nointerpolation",
    "noperspective",
    "out",
    "point",
    "precise",
    "primitives",
    "row_major",
    "sample",
    "shared",
    "snorm",
    "triangle",
    "triangleadj",
    "uniform",
    "unorm",
    "vertices",
];

pub fn is_shader_file(path: &str) -> bool {
    let Some((_, extension)) = path.rsplit_once('.') else {
        return false;
    };
    let extension = extension.to_ascii_lowercase();
    EXTENSIONS.contains(&extension.as_str())
        // Constants that C++ and shaders share.
        || (extension == "h" && path.to_ascii_lowercase().contains("/shaders/"))
}

/// The shader with spaces in place of what C++ does not have, so that
/// everything else keeps its position. Also returns the tokens of attributes,
/// whose arguments are often macros.
fn as_cpp(source: &[u8]) -> (Vec<u8>, Vec<Token>) {
    let (tokens, _) = tokenize(source);
    let mut text = source.to_vec();
    let mut blank = |first: &Token, last: &Token| {
        for byte in text.iter_mut().take(last.end).skip(first.start) {
            if !matches!(*byte, b'\n' | b'\r') {
                *byte = b' ';
            }
        }
    };
    let is = |index: usize, byte: u8| tokens.get(index).is_some_and(|token| token.is(byte));
    let word = |index: usize| {
        tokens
            .get(index)
            .filter(|token| token.is_identifier())
            .map_or("", |token| token.text(source))
    };
    let closing = |open: usize| super::scanner::matching_bracket(&tokens, open);

    let mut attributes = Vec::new();
    let mut has_question = false;
    // Whether the next token begins a statement.
    let mut is_start = true;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        let starts_statement = std::mem::take(&mut is_start);
        match token.kind {
            TokenKind::Punctuation(b';' | b'{' | b'}') => {
                has_question = false;
                is_start = true;
            }
            TokenKind::Punctuation(b'?') => has_question = true,
            TokenKind::Punctuation(b'[')
                if starts_statement
                    || (index > 0
                        && is(index - 1, b')')
                        && STATEMENT_ATTRIBUTES
                            .contains(&word(index + 1).to_ascii_lowercase().as_str())) =>
            {
                let close = closing(index);
                if let Some(last) = tokens.get(close) {
                    blank(token, last);
                    attributes.extend_from_slice(&tokens[index..close]);
                    is_start = true;
                    index = close;
                }
            }
            // `: SV_Position`, `: register(t0)`
            TokenKind::Punctuation(b':') if !has_question && is_semantic(word(index + 1)) => {
                let mut last = index + 1;
                if is(last + 1, b'(') {
                    last = closing(last + 1);
                }
                let ends = tokens.get(last + 1).is_none_or(|next| {
                    matches!(
                        next.kind,
                        TokenKind::Punctuation(b',' | b')' | b';' | b'{' | b'=' | b':')
                    )
                });
                if ends && let Some(last_token) = tokens.get(last) {
                    blank(token, last_token);
                    index = last;
                }
            }
            TokenKind::Identifier
                if MODIFIERS.contains(&word(index)) && !word(index + 1).is_empty() =>
            {
                blank(token, token);
                is_start = starts_statement;
            }
            _ => {}
        }
        index += 1;
    }
    (text, attributes)
}

fn is_semantic(word: &str) -> bool {
    let is_upper = |word: &str| {
        word.len() > 1
            && word
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    };
    matches!(word, "register" | "packoffset")
        || word
            .get(..3)
            .is_some_and(|start| start.eq_ignore_ascii_case("SV_"))
        || is_upper(word)
}

/// The path in `#include "…"` at an offset, without its quotes.
pub fn include_at(text: &str, offset: usize) -> Option<&str> {
    let start = text.get(..offset)?.rfind('\n').map_or(0, |end| end + 1);
    include_path(text.get(start..)?.lines().next()?)
}

fn include_path(line: &str) -> Option<&str> {
    let line = line.trim_start().strip_prefix('#')?.trim_start();
    let path = line.strip_prefix("include")?.trim_start();
    let (open, close) = (path.chars().next()?, path.get(1..)?);
    let end = match open {
        '"' => '"',
        '<' => '>',
        _ => return None,
    };
    close.split_once(end).map(|(path, _)| path)
}

struct ShaderFile {
    path: Arc<str>,
    includes: Vec<String>,
}

pub struct ShaderIndex {
    index: CodeIndex,
    engine_shaders: Option<String>,
    files: HashMap<String, ShaderFile>,
    graph: IncludeGraph,
}

/// Which shaders include which, by key.
#[derive(Default)]
struct IncludeGraph {
    includes: HashMap<String, Vec<String>>,
    included_by: HashMap<String, Vec<String>>,
}

impl IncludeGraph {
    fn reachable<'a>(
        edges: &'a HashMap<String, Vec<String>>,
        start: impl IntoIterator<Item = &'a str>,
    ) -> HashSet<&'a str> {
        let mut queue: VecDeque<&str> = start.into_iter().collect();
        let mut reached: HashSet<&str> = queue.iter().copied().collect();
        while let Some(file) = queue.pop_front() {
            for next in edges.get(file).into_iter().flatten() {
                if reached.insert(next) {
                    queue.push_back(next);
                }
            }
        }
        reached
    }

    fn scope(&self, path: &str) -> Scope<'_> {
        let key = file_key(path);
        let Some((key, _)) = self.includes.get_key_value(&key) else {
            return Scope::default();
        };
        let included = Self::reachable(&self.includes, [key.as_str()]);
        let users = Self::reachable(&self.included_by, [key.as_str()]);
        Scope {
            with_users: Self::reachable(&self.includes, users),
            included,
        }
    }
}

/// The files whose globals one shader sees.
#[derive(Default)]
pub(super) struct Scope<'a> {
    included: HashSet<&'a str>,
    /// Those of the shaders that include it: a `.ush` file often relies on
    /// what came before it there.
    with_users: HashSet<&'a str>,
}

impl Scope<'_> {
    /// The nearest files that have any, or all when none is known to.
    pub(super) fn narrow(&self, mut found: Vec<Found>) -> Vec<Found> {
        for files in [&self.included, &self.with_users] {
            let is_visible = |found: &Found| files.contains(file_key(&found.path).as_str());
            if found.iter().any(is_visible) {
                found.retain(is_visible);
                break;
            }
        }
        found
    }
}

impl ShaderIndex {
    /// Reads every shader below the folders. There are few enough to do this
    /// each time instead of saving an index.
    pub fn build(folders: Vec<PathBuf>, engine_shaders: Option<&Path>) -> Self {
        let stamps = list_files(&folders, is_shader_file);
        let read = parallel_map(&stamps, |stamp| {
            read_source(Path::new(&stamp.path))
                .ok()
                .map(|source| read_shader(&source))
        });
        let mut entries = Vec::new();
        let mut files = HashMap::new();
        for (stamp, read) in stamps.into_iter().zip(read) {
            // Deleted since it was listed, or locked by another program.
            let Some((symbols, includes)) = read else {
                continue;
            };
            files.insert(
                file_key(&stamp.path),
                ShaderFile {
                    path: stamp.path.as_str().into(),
                    includes,
                },
            );
            entries.push((stamp, symbols));
        }
        let mut this = Self {
            index: CodeIndex {
                indexes: vec![Index::in_memory(folders, entries)],
            },
            engine_shaders: engine_shaders.map(normalize),
            files,
            graph: IncludeGraph::default(),
        };
        this.update_graph();
        this.prepare();
        this
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Uses `contents` for a file, or drops the file when `None`.
    pub fn update_files(&mut self, changes: Vec<(String, Option<Vec<u8>>)>) {
        let mut are_includes_changed = false;
        for (path, contents) in changes {
            let key = file_key(&path);
            match contents {
                Some(contents) => {
                    let (symbols, includes) = read_shader(&contents);
                    are_includes_changed |= self
                        .files
                        .get(&key)
                        .is_none_or(|file| file.includes != includes);
                    self.files.insert(
                        key,
                        ShaderFile {
                            path: path.as_str().into(),
                            includes,
                        },
                    );
                    let stamp = FileStamp {
                        path,
                        size: contents.len() as u64,
                        modified: 0,
                    };
                    self.replace_file(stamp, Some(symbols));
                }
                None => {
                    are_includes_changed |= self.files.remove(&key).is_some();
                    let stamp = FileStamp {
                        path,
                        size: 0,
                        modified: 0,
                    };
                    self.replace_file(stamp, None);
                }
            }
        }
        if are_includes_changed {
            self.update_graph();
        }
        self.prepare();
    }

    fn prepare(&mut self) {
        if let Err(error) = self.index.prepare() {
            eprintln!("wu-unreal: indexing shaders: {error:#}");
        }
    }

    fn replace_file(&mut self, stamp: FileStamp, symbols: Option<FileSymbols>) {
        if let Some(index) = self.index.indexes.first_mut() {
            index.replace_file(stamp, symbols);
        }
    }

    fn update_graph(&mut self) {
        let mut by_name: HashMap<&str, Vec<&str>> = HashMap::new();
        for key in self.files.keys() {
            by_name.entry(file_name(key)).or_default().push(key);
        }
        let mut graph = IncludeGraph::default();
        for (key, file) in &self.files {
            let includes: Vec<String> = file
                .includes
                .iter()
                .filter_map(|include| self.find_include(&by_name, key, include))
                .map(str::to_string)
                .collect();
            for include in &includes {
                graph
                    .included_by
                    .entry(include.clone())
                    .or_default()
                    .push(key.clone());
            }
            graph.includes.insert(key.clone(), includes);
        }
        self.graph = graph;
    }

    /// Plugins choose the virtual folder of their shaders in C++, usually as
    /// `/Plugin/Name`, so those are matched by how much of the path agrees.
    fn find_include<'a>(
        &'a self,
        by_name: &HashMap<&str, Vec<&'a str>>,
        from: &str,
        include: &str,
    ) -> Option<&'a str> {
        let exact = |path: String| self.files.get_key_value(&file_key(&path));
        let include = include.replace('\\', "/");
        if let Some(path) = include.strip_prefix("/Engine/") {
            // What the engine generates for each material comes from this file.
            let path = match path {
                "Generated/Material.ush" => "Private/MaterialTemplate.ush",
                path => path,
            };
            let engine = self.engine_shaders.as_ref()?;
            return exact(format!("{engine}/{path}")).map(|(key, _)| key.as_str());
        }
        if !include.starts_with('/') {
            let folder = from.rsplit_once('/').map_or("", |(folder, _)| folder);
            if let Some((key, _)) = exact(join(folder, &include)) {
                return Some(key);
            }
        }
        let wanted = file_key(&include);
        let parts: Vec<&str> = wanted
            .split('/')
            .filter(|part| !matches!(*part, "" | "." | ".." | "plugin" | "project"))
            .collect();
        by_name
            .get(file_name(&wanted))?
            .iter()
            .copied()
            .max_by_key(|key| {
                let same_end = key
                    .rsplit('/')
                    .zip(parts.iter().rev())
                    .take_while(|(left, right)| left == *right)
                    .count();
                let shared = parts
                    .iter()
                    .filter(|part| key.split('/').any(|folder| folder == **part))
                    .count();
                let near = key
                    .split('/')
                    .zip(from.split('/'))
                    .take_while(|(left, right)| left == right)
                    .count();
                (shared, same_end, near)
            })
    }

    pub fn included_file(&self, from: &str, include: &str) -> Option<Arc<str>> {
        let mut by_name: HashMap<&str, Vec<&str>> = HashMap::new();
        for key in self.files.keys() {
            by_name.entry(file_name(key)).or_default().push(key);
        }
        let key = self.find_include(&by_name, &file_key(from), include)?;
        self.files.get(key).map(|file| file.path.clone())
    }

    pub fn definitions(&self, document: &Document, token: usize) -> Option<Target> {
        self.resolver(&document.path).definitions(document, token)
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<Found> {
        self.index.search(query, limit)
    }

    fn resolver(&self, path: &str) -> Resolver<'_> {
        Resolver::for_shader(&self.index, self.graph.scope(path))
    }

    /// Every use of the symbol or local variable at `token`, declarations
    /// included. `read` gives the current text of a file.
    pub fn references(
        &self,
        document: &Document,
        token: usize,
        read: impl Fn(&str) -> Option<Vec<u8>> + Sync,
    ) -> Vec<Reference> {
        let name = document.name(token);
        let resolver = self.resolver(&document.path);
        let target = match resolver.resolve(document, token) {
            Some(Target::Symbols(found)) => found,
            Some(Target::Local(declaration)) => {
                return resolver
                    .local_references(document, declaration)
                    .into_iter()
                    .filter_map(|token| reference(document, token, true))
                    .collect();
            }
            None => return Vec::new(),
        };
        let files = self.index.files_mentioning(name);
        let mut references: Vec<Reference> = parallel_map(&files, |path| {
            let Some(source) = read(path) else {
                return Vec::new();
            };
            let other = Document::shader(path.as_str().into(), source);
            self.resolver(path)
                .uses_of(&other, name, &target)
                .into_iter()
                .filter_map(|token| reference(&other, token, true))
                .collect()
        })
        .into_iter()
        .flatten()
        .collect();
        references.sort();
        references.dedup();
        references
    }
}

fn read_shader(source: &[u8]) -> (FileSymbols, Vec<String>) {
    let (text, attributes) = as_cpp(source);
    let mut symbols = scan(&text);
    symbols.bodies = Vec::new();
    symbols.identifiers.extend(
        attributes
            .iter()
            .filter(|token| token.is_identifier())
            .map(|token| identifier_hash(token.text(source).as_bytes())),
    );
    symbols.identifiers.sort_unstable();
    symbols.identifiers.dedup();
    let includes = String::from_utf8_lossy(source)
        .lines()
        .filter_map(include_path)
        .map(str::to_string)
        .collect();
    (symbols, includes)
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn join(folder: &str, path: &str) -> String {
    let mut parts: Vec<&str> = folder.split('/').collect();
    for part in path.split('/') {
        match part {
            "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

impl Document {
    pub fn shader(path: Arc<str>, source: Vec<u8>) -> Self {
        let (text, attributes) = as_cpp(&source);
        Self::shader_read_as(path, source, &text, attributes)
    }
}

/// Something in C++ that gives a shader a value.
struct CppSource {
    /// What holds it: a parameter struct, or the macro that declares it.
    container: String,
    /// Whether the C++ file names the shader.
    names_shader: bool,
    reference: Reference,
}

/// Where C++ declares the parameter that sets a shader's variable:
/// `SHADER_PARAMETER(FMatrix44f, ViewToClip)`. `buffer` is the `View` in
/// `View.ViewToClip`.
pub fn cpp_parameters(
    index: &CodeIndex,
    shader: &str,
    name: &str,
    buffer: Option<&str>,
) -> Vec<Reference> {
    let mut found = search_cpp(index, name, shader, |path, source| {
        parameters_in(path, source, name)
    });
    let Some(buffer) = buffer.map(str::to_ascii_lowercase) else {
        return nearest(found, shader);
    };
    let is_in_buffer = |source: &CppSource| source.container.to_ascii_lowercase().contains(&buffer);
    if found.iter().any(is_in_buffer) {
        found.retain(is_in_buffer);
    }
    sorted(found)
}

/// Where C++ defines a macro for a shader: `SetDefine(TEXT("NAME"), 1)`.
pub fn cpp_defines(index: &CodeIndex, shader: &str, name: &str) -> Vec<Reference> {
    let quoted = format!("\"{name}\"");
    let found = search_cpp(index, "SetDefine", shader, |path, source| {
        let (tokens, _) = tokenize(source);
        let is_define = |index: usize| {
            tokens[index.saturating_sub(4)..index]
                .iter()
                .any(|token| token.text(source) == "SetDefine")
        };
        tokens
            .iter()
            .enumerate()
            .filter(|(index, token)| {
                token.kind == TokenKind::String && token.text(source) == quoted && is_define(*index)
            })
            .map(|(_, token)| (String::new(), reference_to(path, source, token)))
            .collect()
    });
    nearest(found, shader)
}

fn search_cpp(
    index: &CodeIndex,
    mentioned: &str,
    shader: &str,
    search: impl Fn(&str, &[u8]) -> Vec<(String, Reference)> + Sync,
) -> Vec<CppSource> {
    let shader = file_name(shader);
    parallel_map(&index.files_mentioning(mentioned), |path| {
        let Ok(source) = read_source(Path::new(path)) else {
            return Vec::new();
        };
        let found = search(path, &source);
        let names_shader = !found.is_empty() && String::from_utf8_lossy(&source).contains(shader);
        found
            .into_iter()
            .map(|(container, reference)| CppSource {
                container,
                names_shader,
                reference,
            })
            .collect()
    })
    .into_iter()
    .flatten()
    .collect()
}

/// Different shaders' parameters share names such as `NumGroups`. Those next to
/// where C++ names this shader are its own, and failing that, those in the same
/// plugin.
fn nearest(mut found: Vec<CppSource>, shader: &str) -> Vec<Reference> {
    if found.iter().any(|source| source.names_shader) {
        found.retain(|source| source.names_shader);
    }
    let shared = |source: &CppSource| {
        source
            .reference
            .path
            .split('/')
            .zip(shader.split('/'))
            .take_while(|(left, right)| left.eq_ignore_ascii_case(right))
            .count()
    };
    if let Some(most) = found.iter().map(shared).max() {
        found.retain(|source| shared(source) == most);
    }
    sorted(found)
}

fn sorted(found: Vec<CppSource>) -> Vec<Reference> {
    let mut references: Vec<Reference> = found.into_iter().map(|source| source.reference).collect();
    references.sort();
    references.dedup();
    references
}

fn reference_to(path: &str, source: &[u8], token: &Token) -> Reference {
    Reference {
        path: path.into(),
        line: token.line,
        column: super::scanner::column_at(source, token.start),
        length: (token.end - token.start) as u32,
        is_certain: true,
    }
}

fn parameters_in(path: &str, source: &[u8], name: &str) -> Vec<(String, Reference)> {
    // Most macros are calls, but the view's parameters are listed in a `#define`.
    let (tokens, directives) = tokenize(source);
    let mut found = Vec::new();
    for tokens in [tokens, directives] {
        let text = |index: usize| tokens.get(index).map_or("", |token| token.text(source));
        let mut container = None;
        for (index, token) in tokens.iter().enumerate() {
            if !token.is_identifier() || !tokens.get(index + 1).is_some_and(|next| next.is(b'(')) {
                continue;
            }
            let called = text(index);
            if called.starts_with("BEGIN_") && called.contains("STRUCT") {
                container = Some(text(index + 2).to_string());
                continue;
            }
            if !called.contains("SHADER_PARAMETER") && !called.contains("UNIFORM_BUFFER_MEMBER") {
                continue;
            }
            let close = super::scanner::matching_bracket(&tokens, index + 1);
            let declared =
                super::scanner::split_arguments(tokens.get(index + 2..close).unwrap_or_default())
                    .get(1)
                    .and_then(|argument| argument.first().copied())
                    .filter(|token| token.text(source) == name);
            if let Some(declared) = declared {
                found.push((
                    // Only the macro's own name tells in `VIEW_UNIFORM_BUFFER_MEMBER`.
                    container.clone().unwrap_or_else(|| called.to_string()),
                    reference_to(path, source, &declared),
                ));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_index::resolver::Target;
    use std::fs;

    const COMMON: &str = "
        #pragma once
        float3 Shade(float3 Normal);
        struct FSurface
        {
            nointerpolation float4 Tint : TEXCOORD0;
            float Depth : SV_Depth;
        };
        float Scale;
        #define SHARED_LIMIT 4
    ";
    const MAIN: &str = "
        #include \"Common.ush\"
        #include \"/Plugin/Fog/Private/Fog.ush\"
        StructuredBuffer<FSurface> Surfaces : register(t0);
        groupshared uint Totals[SHARED_LIMIT];
        float Output;

        [numthreads(SHARED_LIMIT, 8, 1)]
        void MainCS(in uint3 Id : SV_DispatchThreadID, inout FSurface Result)
        {
            [unroll]
            for (uint Index = 0; Index < SHARED_LIMIT; ++Index)
            {
                Result.Tint = Surfaces[Index].Tint * (Index > 1 ? SHARED_LIMIT : Scale);
            }
            Output = FogAmount(Result.Depth) + Id.x;
        }
    ";

    fn fixture(directory: &Path) -> ShaderIndex {
        let shaders = directory.join("Game/Shaders");
        let fog = directory.join("Plugins/Fog/Shaders/Private");
        fs::create_dir_all(&shaders).unwrap();
        fs::create_dir_all(&fog).unwrap();
        fs::write(shaders.join("Main.usf"), MAIN).unwrap();
        fs::write(shaders.join("Common.ush"), COMMON).unwrap();
        fs::write(shaders.join("Other.usf"), "float Output; float Scale;").unwrap();
        fs::write(
            fog.join("Fog.ush"),
            "float FogAmount(float Depth) { return Scale; }",
        )
        .unwrap();
        ShaderIndex::build(vec![directory.to_path_buf()], None)
    }

    /// The document, and the token at `|` in `context`, which is found in it.
    fn at(directory: &Path, context: &str) -> (Document, usize) {
        let offset = context.find('|').unwrap();
        let offset = MAIN.find(&context.replace('|', "")).unwrap() + offset;
        let path = normalize(&directory.join("Game/Shaders/Main.usf"));
        let document = Document::shader(path.as_str().into(), MAIN.into());
        let token = document.token_at(offset).unwrap();
        (document, token)
    }

    #[test]
    fn finds_definitions_in_included_shaders() {
        let directory = tempfile::tempdir().unwrap();
        let index = fixture(directory.path());
        for (context, expected) in [
            ("Result.|Tint = ", "Common.ush FSurface::Tint"),
            ("Surfaces[Index].|Tint", "Common.ush FSurface::Tint"),
            ("inout |FSurface", "Common.ush ::FSurface"),
            ("= |Surfaces[", "Main.usf ::Surfaces"),
            ("< |SHARED_LIMIT", "Common.ush ::SHARED_LIMIT"),
            (": |Scale)", "Common.ush ::Scale"),
            ("numthreads(|SHARED_LIMIT", "Common.ush ::SHARED_LIMIT"),
            ("|FogAmount(Result", "Fog.ush ::FogAmount"),
            ("FogAmount(|Result", "local 8"),
            ("+ |Id.x", "local 8"),
            ("Surfaces[|Index]", "local 11"),
        ] {
            let (document, token) = at(directory.path(), context);
            let found = match index.definitions(&document, token) {
                Some(Target::Symbols(found)) => found
                    .iter()
                    .map(|found| {
                        let symbol = &found.symbol;
                        format!(
                            "{} {}::{}",
                            file_name(&found.path),
                            symbol.container,
                            symbol.name
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
                Some(Target::Local(declaration)) => {
                    format!("local {}", document.token(declaration).unwrap().line)
                }
                None => "nothing".to_string(),
            };
            assert_eq!(found, expected, "{context}");
        }
    }

    #[test]
    fn leaves_out_references_in_unrelated_shaders() {
        let directory = tempfile::tempdir().unwrap();
        let mut index = fixture(directory.path());
        let places = |index: &ShaderIndex, context: &str| {
            let (document, token) = at(directory.path(), context);
            index
                .references(&document, token, |path| read_source(Path::new(path)).ok())
                .iter()
                .map(|found| format!("{}:{}", file_name(&found.path), found.line))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            places(&index, "|Output = Fog"),
            ["Main.usf:5", "Main.usf:15"]
        );
        let limit = [
            "Common.ush:9",
            "Main.usf:4",
            "Main.usf:7",
            "Main.usf:11",
            "Main.usf:13",
        ];
        assert_eq!(places(&index, "< |SHARED_LIMIT"), limit);
        // `Fog.ush` includes nothing, and gets the name from what includes it.
        let scale = ["Common.ush:8", "Main.usf:13", "Fog.ush:0"];
        assert_eq!(places(&index, ": |Scale)"), scale);

        let other = normalize(&directory.path().join("Game/Shaders/Other.usf"));
        let text = "#include \"Common.ush\"\nfloat Twice() { return Scale; }";
        fs::write(&other, text).unwrap();
        index.update_files(vec![(other, Some(text.into()))]);
        let scale = ["Common.ush:8", "Main.usf:13", "Other.usf:1", "Fog.ush:0"];
        assert_eq!(places(&index, ": |Scale)"), scale);
    }

    #[test]
    fn follows_includes() {
        let directory = tempfile::tempdir().unwrap();
        let index = fixture(directory.path());
        let main = normalize(&directory.path().join("Game/Shaders/Main.usf"));
        let include = |line: &str| {
            let offset = MAIN.find(line).unwrap() + 12;
            let found = index.included_file(&main, include_at(MAIN, offset)?)?;
            Some(file_name(&found).to_string())
        };
        assert_eq!(include("#include \"Common").as_deref(), Some("Common.ush"));
        assert_eq!(include("#include \"/Plugin").as_deref(), Some("Fog.ush"));
        assert_eq!(include("StructuredBuffer<"), None);
    }

    #[test]
    fn finds_what_cpp_gives_a_shader() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("Source");
        fs::create_dir_all(&source).unwrap();
        fs::write(
            source.join("Main.cpp"),
            "BEGIN_SHADER_PARAMETER_STRUCT(FParameters, )
                SHADER_PARAMETER(float, Output)
                SHADER_PARAMETER_ARRAY(FVector4f, Colors, [4])
            END_SHADER_PARAMETER_STRUCT()
            void Modify() { Environment.SetDefine(TEXT(\"THREADS\"), 8); }
            IMPLEMENT_GLOBAL_SHADER(FMainCS, \"/Game/Main.usf\", \"MainCS\", SF_Compute);",
        )
        .unwrap();
        fs::write(
            source.join("Other.cpp"),
            "SHADER_PARAMETER(float, Output) Environment.SetDefine(TEXT(\"THREADS\"), 4);",
        )
        .unwrap();
        fs::write(
            source.join("SceneView.h"),
            "#define VIEW_UNIFORM_BUFFER_MEMBER_TABLE \\\n\
             VIEW_UNIFORM_BUFFER_MEMBER(FMatrix44f, ViewToClip) \\\n
             BEGIN_UNIFORM_BUFFER_STRUCT(FShadowParameters, )
             SHADER_PARAMETER(FMatrix44f, ViewToClip)",
        )
        .unwrap();
        let mut index = Index::open(vec![source], directory.path().join("index"), "test".into());
        let refreshed = index.start_refresh().run(false, &|_, _| {}).unwrap();
        index.finish_refresh(refreshed).unwrap();
        let index = CodeIndex {
            indexes: vec![index],
        };
        let places = |found: Vec<Reference>| {
            found
                .iter()
                .map(|found| format!("{}:{}", file_name(&found.path), found.line))
                .collect::<Vec<_>>()
        };
        let parameters = |name, buffer| places(cpp_parameters(&index, "Main.usf", name, buffer));
        assert_eq!(parameters("Output", None), ["Main.cpp:1"]);
        assert_eq!(parameters("Colors", None), ["Main.cpp:2"]);
        assert_eq!(parameters("ViewToClip", Some("View")), ["SceneView.h:1"]);
        assert_eq!(parameters("ViewToClip", Some("Shadow")), ["SceneView.h:4"]);
        assert_eq!(
            places(cpp_defines(&index, "Main.usf", "THREADS")),
            ["Main.cpp:4"]
        );
    }
}
