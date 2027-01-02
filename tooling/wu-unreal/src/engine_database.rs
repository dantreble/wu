//! Compile commands for engine modules that UnrealBuildTool leaves out of the
//! database. A launcher engine ships its modules prebuilt, so UBT has nothing
//! to compile for them and lists only the project's files; clangd then cannot
//! index engine `.cpp` files. The commands are rebuilt from the project's own
//! compiler flags, each module's include paths in the module graph, and the
//! `Definitions.<Module>.h` the engine ships for every module.
//!
//! A source build does list its engine files. Those are only merged for indexing.

use crate::index_scope::{ModuleExport, TargetExport, normalize_dir, normalize_path};
use crate::setup::msvc_minor_in;
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::{Path, PathBuf};

/// Source folders that only build on other platforms.
const OTHER_PLATFORM_DIRECTORIES: &[&str] = &[
    "android",
    "apple",
    "ios",
    "linux",
    "linuxarm64",
    "mac",
    "tvos",
    "unix",
    "visionos",
];

/// Where [`add_precompiled_headers`] writes, in the compile database folder.
pub const PRECOMPILED_HEADERS_DIR: &str = "precompiled-headers";

/// UnrealBuildTool's default size for a unity file (`NumIncludedBytesPerUnityCPP`).
const UNITY_FILE_BYTES: u64 = 384 * 1024;

/// Engine modules whose sources clang only compiles one at a time. Their build
/// rules do not tell them apart: UnrealBuildTool merges every engine module.
const UNMERGED_MODULES: &[&str] = &["CQTest"];

pub struct CommandTemplate {
    compiler: String,
    directory: String,
    flags: Vec<String>,
    fallback_definitions: Option<String>,
}

impl CommandTemplate {
    /// Reads the response files of one of the project's own entries.
    pub fn from_project_entries(entries: &[Value], project_dir: &Path) -> Result<Self> {
        let project_prefix = normalize_dir(&project_dir.to_string_lossy());
        for entry in entries {
            let (Some(file), Some(command), Some(directory)) = (
                entry.get("file").and_then(Value::as_str),
                entry.get("command").and_then(Value::as_str),
                entry.get("directory").and_then(Value::as_str),
            ) else {
                continue;
            };
            if !normalize_path(file).starts_with(&project_prefix) {
                continue;
            }
            let Some((compiler, response_file)) = split_command(command) else {
                continue;
            };
            return Self::from_response_file(compiler, directory, &response_file);
        }
        bail!("no project entry with a response file to copy compiler flags from")
    }

    fn from_response_file(compiler: String, directory: &str, path: &Path) -> Result<Self> {
        let mut flags = Vec::new();
        let mut fallback_definitions = None;
        for line in read_lines(path)? {
            if let Some(shared) = line.strip_prefix('@') {
                flags.extend(
                    read_lines(Path::new(unquote(shared)))?
                        .into_iter()
                        .filter(|line| !is_unsupported_flag(line)),
                );
            } else if let Some(definitions) = line.strip_prefix("/FI") {
                fallback_definitions = Some(unquote(definitions).to_string());
            } else if !is_per_file_flag(&line) && !is_unsupported_flag(&line) {
                flags.push(line);
            }
        }
        flags.extend(clangd_flags(&compiler));
        Ok(Self {
            compiler,
            directory: directory.to_string(),
            flags,
            fallback_definitions,
        })
    }
}

/// The project's .clangd adds these, but clangd only applies a .clangd to files
/// under its folder, and the engine lives elsewhere.
fn clangd_flags(compiler: &str) -> Vec<String> {
    let mut flags = vec!["/U_MSVC_TRADITIONAL".to_string()];
    if let Some(minor) = msvc_minor_in(compiler) {
        flags.push(format!("-fms-compatibility-version=19.{minor}"));
    }
    flags
}

/// `"cl.exe" @"file.rsp"` → (`"cl.exe"`, `file.rsp`). A source file may follow.
pub(crate) fn split_command(command: &str) -> Option<(String, PathBuf)> {
    let (compiler, rest) = command.split_once(" @")?;
    let rest = rest.trim();
    let response_file = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest,
    };
    Some((compiler.trim().to_string(), PathBuf::from(response_file)))
}

pub(crate) fn unquote(text: &str) -> &str {
    text.trim().trim_matches('"')
}

pub(crate) fn read_lines(path: &Path) -> Result<Vec<String>> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// Flags naming the project file's own source, outputs or precompiled header.
pub(crate) fn is_per_file_flag(line: &str) -> bool {
    line.starts_with('"')
        || [
            "/Fo",
            "/Fp",
            "/Fd",
            "/Yu",
            "/Yc",
            "/experimental:log",
            "/sourceDependencies",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
}

/// MSVC-only flags the project's .clangd removes.
fn is_unsupported_flag(line: &str) -> bool {
    line == "/FS"
        || ["/d2", "/experimental:", "/analyze"]
            .iter()
            .any(|prefix| line.starts_with(prefix))
}

/// Points each entry at a copy of its response files in `response_dir`, with
/// `virtual_roots` replaced. Building the project rewrites the originals, and
/// recent engines then use a drive that exists only while the build runs. Copies
/// the headers with the module's definitions too, which a build also rewrites.
pub fn copy_response_files(
    entries: &mut [Value],
    response_dir: &Path,
    virtual_roots: &[(String, PathBuf)],
) -> Result<()> {
    if response_dir.exists() {
        fs::remove_dir_all(response_dir)
            .with_context(|| format!("clearing {}", response_dir.display()))?;
    }
    fs::create_dir_all(response_dir)?;
    let mut copies = HashMap::new();
    for entry in entries {
        let Some((compiler, response_file)) = entry
            .get("command")
            .and_then(Value::as_str)
            .and_then(split_command)
        else {
            continue;
        };
        if !response_file.exists() {
            continue;
        }
        let copy = copy_response_file(&response_file, response_dir, virtual_roots, &mut copies)?;
        entry["command"] = json!(format!("{compiler} @\"{copy}\""));
    }
    Ok(())
}

fn copy_response_file(
    path: &Path,
    response_dir: &Path,
    virtual_roots: &[(String, PathBuf)],
    copies: &mut HashMap<String, String>,
) -> Result<String> {
    let key = normalize_path(&path.to_string_lossy());
    if let Some(copy) = copies.get(&key) {
        return Ok(copy.clone());
    }
    // Modules can have files of the same name.
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let target = response_dir.join(format!("{}.{name}", hash_of(&key)));
    let copy = forward_slashes(&target);
    copies.insert(key, copy.clone());

    let mut lines = Vec::new();
    for line in read_lines(path)? {
        let line = replace_virtual_roots(&line, virtual_roots);
        if let Some(definitions) = line.strip_prefix("/FI").map(unquote)
            && let Some(copy) = copy_definitions(Path::new(definitions), response_dir)?
        {
            lines.push(format!("/FI\"{copy}\""));
            continue;
        }
        match line
            .strip_prefix('@')
            .map(|nested| Path::new(unquote(nested)))
        {
            Some(nested) if nested.exists() => {
                let nested = copy_response_file(nested, response_dir, virtual_roots, copies)?;
                lines.push(format!("@\"{nested}\""));
            }
            _ => lines.push(line),
        }
    }
    fs::write(&target, lines.join("\n"))
        .with_context(|| format!("writing {}", target.display()))?;
    Ok(copy)
}

/// Copies `Definitions.h` and the like, with what they include from beside them.
/// The names stay, because that is how they are included and recognized. `None`
/// for other headers.
fn copy_definitions(path: &Path, response_dir: &Path) -> Result<Option<String>> {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let is_definitions = name.starts_with("Definitions.") || name.starts_with("SharedDefinitions.");
    if !is_definitions || !path.is_file() {
        return Ok(None);
    }
    let folder = path.parent().unwrap_or(Path::new(""));
    let target_folder = response_dir.join(hash_of(&normalize_path(&folder.to_string_lossy())));
    let target = target_folder.join(name);
    if !target.exists() {
        fs::create_dir_all(&target_folder)?;
        fs::copy(path, &target).with_context(|| format!("copying {}", path.display()))?;
        for line in read_lines(path)? {
            if let Some(included) = line.strip_prefix("#include ").map(unquote) {
                copy_definitions(&folder.join(included), response_dir)?;
            }
        }
    }
    Ok(Some(forward_slashes(&target)))
}

fn hash_of(text: &str) -> String {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn replace_virtual_roots(line: &str, virtual_roots: &[(String, PathBuf)]) -> String {
    let mut line = line.to_string();
    for (root, directory) in virtual_roots {
        let directory = format!("{}/", forward_slashes(directory).trim_end_matches('/'));
        line = line
            .replace(&format!("{}/", root.replace('\\', "/")), &directory)
            .replace(&format!("{}\\", root.replace('/', "\\")), &directory);
    }
    line
}

pub struct EngineEntries {
    /// One entry per source file, which gives a file its flags when opened.
    pub entries: Vec<Value>,
    /// Files that include many sources each, like UBT's unity builds. Indexing
    /// these parses the headers once per group instead of once per source.
    pub unity_entries: Vec<Value>,
    pub modules: usize,
}

/// Entries for every engine module in `module_names` that has none in
/// `existing`. Writes one response file per module into `response_dir`.
pub fn engine_entries(
    export: &TargetExport,
    module_names: &HashSet<String>,
    existing: &[Value],
    engine_root: &Path,
    platform: &str,
    template: &CommandTemplate,
    response_dir: &Path,
) -> Result<EngineEntries> {
    let engine_prefix = normalize_dir(&engine_root.to_string_lossy());
    let covered = covered_directories(existing);
    if response_dir.exists() {
        fs::remove_dir_all(response_dir)
            .with_context(|| format!("clearing {}", response_dir.display()))?;
    }
    fs::create_dir_all(response_dir)?;

    let mut names: Vec<&String> = module_names.iter().collect();
    names.sort();
    let mut entries = Vec::new();
    let mut unity_entries = Vec::new();
    let mut modules = 0;
    for name in names {
        let Some(module) = export.modules().get(name) else {
            continue;
        };
        let directory = normalize_dir(&module.directory);
        if module.r#type != "CPlusPlus"
            || !directory.starts_with(&engine_prefix)
            || covered.contains(&directory)
        {
            continue;
        }
        let module_dir = Path::new(&module.directory);
        let mut sources = Vec::new();
        collect_sources(module_dir, &mut sources)?;
        if sources.is_empty() {
            continue;
        }
        sources.sort();

        let response_file = response_dir.join(format!("{name}.rsp"));
        let mut lines = template.flags.clone();
        for include in module_include_directories(export, name, module, platform) {
            lines.push(format!("/I \"{}\"", forward_slashes(&include)));
        }
        let mut forced_includes: Vec<String> =
            module_forced_includes(name, module_dir, engine_root, platform)
                .iter()
                .map(|path| forward_slashes(path))
                .collect();
        if forced_includes.is_empty() {
            forced_includes.extend(template.fallback_definitions.clone());
        }
        // A borrowed module's Definitions.<Module>.h includes the owner's
        // SharedDefinitions header by bare name, so its folder must be searched.
        for include in &forced_includes {
            if let Some(folder) = include.rsplit_once('/').map(|(folder, _)| folder) {
                lines.push(format!("/I \"{folder}\""));
            }
        }
        for include in forced_includes {
            lines.push(format!("/FI\"{include}\""));
        }
        fs::write(&response_file, lines.join("\n"))
            .with_context(|| format!("writing {}", response_file.display()))?;

        let response_file = forward_slashes(&response_file);
        let entry = |path: &Path| {
            let file = forward_slashes(path);
            json!({
                "file": file,
                "directory": template.directory,
                "command": format!("{} @\"{response_file}\" \"{file}\"", template.compiler),
            })
        };
        for (index, group) in unity_groups(&sources)?.into_iter().enumerate() {
            let unity_file = response_dir.join(format!("Module.{name}.{}.cpp", index + 1));
            write_unity_file(&unity_file, &group)?;
            unity_entries.push(entry(&unity_file));
        }
        entries.extend(sources.iter().map(|source| entry(source)));
        modules += 1;
    }
    Ok(EngineEntries {
        entries,
        unity_entries,
        modules,
    })
}

fn write_unity_file(path: &Path, sources: &[&PathBuf]) -> Result<()> {
    let includes: String = sources
        .iter()
        .map(|source| format!("#include \"{}\"\n", forward_slashes(source)))
        .collect();
    fs::write(path, includes).with_context(|| format!("writing {}", path.display()))
}

#[derive(PartialEq, Eq, Hash)]
struct SourceBuildFlags {
    compiler: String,
    directory: String,
    module: String,
    lines: Vec<String>,
}

/// Unity files covering every file under `Engine` in `entries`. Files that cannot
/// be merged get their own, because clangd is told to skip the originals.
pub fn merge_source_build_entries(
    entries: &[Value],
    engine_root: &Path,
    output_dir: &Path,
) -> Result<Vec<Value>> {
    if output_dir.exists() {
        fs::remove_dir_all(output_dir)
            .with_context(|| format!("clearing {}", output_dir.display()))?;
    }
    let engine_prefix = normalize_dir(&engine_root.join("Engine").to_string_lossy());
    let mut sources_by_flags: HashMap<SourceBuildFlags, Vec<PathBuf>> = HashMap::new();
    for entry in entries {
        let (Some(file), Some(command), Some(directory)) = (
            entry.get("file").and_then(Value::as_str),
            entry.get("command").and_then(Value::as_str),
            entry.get("directory").and_then(Value::as_str),
        ) else {
            continue;
        };
        let source = PathBuf::from(file);
        // UBT also lists generated files that do not exist yet.
        if !normalize_path(file).starts_with(&engine_prefix) || !source.is_file() {
            continue;
        }
        let flags = source_build_flags(command, directory)
            .with_context(|| format!("reading the compiler flags of {file}"))?;
        sources_by_flags.entry(flags).or_default().push(source);
    }
    if sources_by_flags.is_empty() {
        return Ok(Vec::new());
    }

    fs::create_dir_all(output_dir)?;
    let mut unity_entries = Vec::new();
    for (flags, mut sources) in sources_by_flags {
        // Names must not depend on other modules, or clangd indexes files again
        // when the project starts using another module.
        let mut hasher = DefaultHasher::new();
        flags.hash(&mut hasher);
        let name = format!("Module.{}.{:016x}", flags.module, hasher.finish());
        let response_file = output_dir.join(format!("{name}.rsp"));
        fs::write(&response_file, flags.lines.join("\n"))
            .with_context(|| format!("writing {}", response_file.display()))?;
        let response_file = forward_slashes(&response_file);

        sources.sort();
        sources.dedup();
        let (merged, separate): (Vec<PathBuf>, Vec<PathBuf>) = sources
            .into_iter()
            .partition(|source| can_merge(source, &flags.module));
        let mut unity_files: Vec<(PathBuf, Vec<&PathBuf>)> = unity_groups(&merged)?
            .into_iter()
            .enumerate()
            .map(|(index, group)| (output_dir.join(format!("{name}.{}.cpp", index + 1)), group))
            .collect();
        for source in &separate {
            let mut hasher = DefaultHasher::new();
            normalize_path(&source.to_string_lossy()).hash(&mut hasher);
            let file_name = source.file_name().unwrap_or_default().to_string_lossy();
            let unity_file = output_dir.join(format!("{:016x}.{file_name}", hasher.finish()));
            unity_files.push((unity_file, vec![source]));
        }
        for (unity_file, group) in unity_files {
            write_unity_file(&unity_file, &group)?;
            let file = forward_slashes(&unity_file);
            unity_entries.push(json!({
                "file": file,
                "directory": flags.directory,
                "command": format!("{} @\"{response_file}\" \"{file}\"", flags.compiler),
            }));
        }
    }
    unity_entries.sort_by(|a, b| a["file"].as_str().cmp(&b["file"].as_str()));
    Ok(unity_entries)
}

/// UnrealHeaderTool's output is merged already, and C files need their own language.
fn can_merge(source: &Path, module: &str) -> bool {
    let name = source.to_string_lossy().to_lowercase();
    name.ends_with(".cpp") && !name.ends_with(".gen.cpp") && !UNMERGED_MODULES.contains(&module)
}

/// The flags of one entry without its source and outputs, so that files which
/// can be compiled together compare equal.
fn source_build_flags(command: &str, directory: &str) -> Result<SourceBuildFlags> {
    let (compiler, response_file) = split_command(command).context("no response file")?;
    // UBT writes engine paths relative to the entry's folder.
    let folder = Path::new(directory);
    let mut module = None;
    let mut lines = Vec::new();
    for line in read_lines(&folder.join(response_file))? {
        if let Some(shared) = line.strip_prefix('@') {
            let shared = folder.join(unquote(shared));
            module = module.or_else(|| module_of_shared_response_file(&shared));
            lines.push(format!("@\"{}\"", forward_slashes(&shared)));
        } else if !is_per_file_flag(&line) && !is_unsupported_flag(&line) {
            lines.push(line);
        }
    }
    lines.extend(clangd_flags(&compiler));
    Ok(SourceBuildFlags {
        compiler,
        directory: directory.to_string(),
        module: module.unwrap_or_else(|| "Engine".to_string()),
        lines,
    })
}

/// `Core.Shared.rsp`, or a copy named `<hash>.Core.Shared.rsp` → `Core`.
fn module_of_shared_response_file(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?.strip_suffix(".Shared.rsp")?;
    name.rsplit('.').next().map(str::to_string)
}

/// Splits a module's sources, in order, into groups of about `UNITY_FILE_BYTES`.
fn unity_groups(sources: &[PathBuf]) -> Result<Vec<Vec<&PathBuf>>> {
    let mut groups: Vec<Vec<&PathBuf>> = Vec::new();
    let mut group_bytes = 0;
    for source in sources {
        let bytes = fs::metadata(source)
            .with_context(|| format!("reading {}", source.display()))?
            .len();
        match groups.last_mut() {
            Some(group) if group_bytes + bytes <= UNITY_FILE_BYTES => {
                group.push(source);
                group_bytes += bytes;
            }
            _ => {
                groups.push(vec![source]);
                group_bytes = bytes;
            }
        }
    }
    Ok(groups)
}

/// Every directory that holds, at any depth, a file already in the database.
fn covered_directories(entries: &[Value]) -> HashSet<String> {
    let mut covered = HashSet::new();
    for file in entries
        .iter()
        .filter_map(|entry| entry.get("file").and_then(Value::as_str))
    {
        let file = normalize_path(file);
        let mut end = file.len();
        while let Some(slash) = file[..end].rfind('/') {
            if !covered.insert(file[..=slash].to_string()) {
                break;
            }
            end = slash;
        }
    }
    covered
}

fn collect_sources(directory: &Path, sources: &mut Vec<PathBuf>) -> Result<()> {
    let entries =
        fs::read_dir(directory).with_context(|| format!("reading {}", directory.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if OTHER_PLATFORM_DIRECTORIES.contains(&name.as_str()) || has_build_rules(&path)? {
                continue;
            }
            collect_sources(&path, sources)?;
        } else if path.extension().is_some_and(|extension| extension == "cpp") {
            sources.push(path);
        }
    }
    Ok(())
}

/// A nested module: its files get that module's own include paths.
fn has_build_rules(directory: &Path) -> Result<bool> {
    for entry in fs::read_dir(directory)? {
        if entry?.file_name().to_string_lossy().ends_with(".Build.cs") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The module's own include paths, then the public ones of every module it
/// can include from, following public dependencies the way UBT does.
fn module_include_directories(
    export: &TargetExport,
    name: &str,
    module: &ModuleExport,
    platform: &str,
) -> Vec<PathBuf> {
    let module_dir = Path::new(&module.directory);
    let mut includes: Vec<PathBuf> = Vec::new();
    includes.push(module_dir.to_path_buf());
    includes.extend(
        module
            .private_include_paths
            .iter()
            .chain(&module.internal_include_paths)
            .chain(&module.public_include_paths)
            .chain(&module.public_system_include_paths)
            .map(PathBuf::from),
    );
    includes.extend(generated_directories(name, module_dir, platform));

    let mut visited: HashSet<&str> = HashSet::from([name]);
    let mut queue: VecDeque<&str> = module
        .public_dependency_modules
        .iter()
        .chain(&module.private_dependency_modules)
        .chain(&module.public_include_path_modules)
        .chain(&module.private_include_path_modules)
        .map(String::as_str)
        .collect();
    while let Some(dependency_name) = queue.pop_front() {
        if !visited.insert(dependency_name) {
            continue;
        }
        let Some(dependency) = export.modules().get(dependency_name) else {
            continue;
        };
        includes.extend(
            dependency
                .public_include_paths
                .iter()
                .chain(&dependency.public_system_include_paths)
                .chain(&dependency.internal_include_paths)
                .map(PathBuf::from),
        );
        includes.extend(generated_directories(
            dependency_name,
            Path::new(&dependency.directory),
            platform,
        ));
        queue.extend(
            dependency
                .public_dependency_modules
                .iter()
                .chain(&dependency.public_include_path_modules)
                .map(String::as_str),
        );
    }

    let mut seen = HashSet::new();
    includes.retain(|include| seen.insert(normalize_path(&include.to_string_lossy())));
    includes
}

/// The engine or plugin folder that owns a module: the parent of its `Source`.
fn module_root(module_dir: &Path) -> Option<&Path> {
    module_dir
        .ancestors()
        .find(|ancestor| ancestor.file_name().is_some_and(|name| name == "Source"))
        .and_then(Path::parent)
}

fn generated_directories(name: &str, module_dir: &Path, platform: &str) -> Vec<PathBuf> {
    let Some(root) = module_root(module_dir) else {
        return Vec::new();
    };
    let inc = root
        .join("Intermediate/Build")
        .join(platform)
        .join("UnrealEditor/Inc")
        .join(name);
    ["UHT", "VNI"]
        .iter()
        .map(|kind| inc.join(kind))
        .filter(|directory| directory.is_dir())
        .collect()
}

/// The folder where UBT left a module's generated Definitions and PCH headers.
fn module_build_directory(root: &Path, name: &str, platform: &str) -> Option<PathBuf> {
    let build = root.join("Intermediate/Build").join(platform);
    [build.join("x64"), build]
        .into_iter()
        .map(|base| base.join("UnrealEditor/Development").join(name))
        .find(|directory| directory.is_dir())
}

/// What UBT force-includes when it builds the module: its private PCH wrapper
/// (which includes the module's Definitions.h), or the shared PCH it borrows
/// followed by its own Definitions.<Module>.h, or just Definitions.h.
fn module_forced_includes(
    name: &str,
    module_dir: &Path,
    engine_root: &Path,
    platform: &str,
) -> Vec<PathBuf> {
    let Some(directory) =
        module_root(module_dir).and_then(|root| module_build_directory(root, name, platform))
    else {
        return Vec::new();
    };
    let private_pch = directory.join(format!("PCH.{name}.h"));
    if private_pch.is_file() {
        return vec![private_pch];
    }
    let shared_definitions = directory.join(format!("Definitions.{name}.h"));
    if shared_definitions.is_file() {
        let mut includes = Vec::new();
        if let Some(shared_pch) = shared_pch_for(&shared_definitions, engine_root, platform) {
            includes.push(shared_pch);
        }
        includes.push(shared_definitions);
        return includes;
    }
    let definitions = directory.join("Definitions.h");
    if definitions.is_file() {
        vec![definitions]
    } else {
        Vec::new()
    }
}

/// `Definitions.UMG.h` starts with `#include "SharedDefinitions.Engine.Cpp20.h"`,
/// naming the module whose shared PCH UMG builds with: `SharedPCH.Engine.Cpp20.h`.
fn shared_pch_for(definitions: &Path, engine_root: &Path, platform: &str) -> Option<PathBuf> {
    let contents = fs::read_to_string(definitions).ok()?;
    let shared = contents
        .lines()
        .find_map(|line| line.trim().strip_prefix("#include \"SharedDefinitions."))?
        .strip_suffix(".h\"")?;
    let (owner, _variant) = shared.split_once('.')?;
    let owner_directory = module_build_directory(&engine_root.join("Engine"), owner, platform)?;
    let header = owner_directory.join(format!("SharedPCH.{shared}.h"));
    header.is_file().then_some(header)
}

/// Adds the precompiled header each project and plugin module builds with.
/// UnrealBuildTool leaves it out of the database, but a normal build includes it
/// in every file, and code that relies on it would show errors that are not real.
///
/// The header's source is used, not the wrapper a build generates, so projects
/// that were never built work too. The entries must point at copies of their
/// response files, because these are changed.
pub fn add_precompiled_headers(
    entries: &[Value],
    export: &TargetExport,
    engine_root: &Path,
    platform: &str,
    output_dir: &Path,
) -> Result<usize> {
    if output_dir.exists() {
        fs::remove_dir_all(output_dir)
            .with_context(|| format!("clearing {}", output_dir.display()))?;
    }
    fs::create_dir_all(output_dir)?;
    let engine_prefix = normalize_dir(&engine_root.join("Engine").to_string_lossy());
    let module_directories: HashMap<String, &str> = export
        .modules()
        .iter()
        .filter(|(_, module)| !module.directory.is_empty())
        .map(|(name, module)| (normalize_dir(&module.directory), name.as_str()))
        .collect();
    let shared_headers = SharedHeaders::new(export);
    let mut lines_by_module: HashMap<String, Vec<String>> = HashMap::new();
    let mut changed = HashSet::new();
    for entry in entries {
        let (Some(file), Some(command)) = (
            entry.get("file").and_then(Value::as_str),
            entry.get("command").and_then(Value::as_str),
        ) else {
            continue;
        };
        let file = normalize_path(file);
        if file.starts_with(&engine_prefix) || !file.ends_with(".cpp") {
            continue;
        }
        let Some((_, response_file)) = split_command(command) else {
            continue;
        };
        if !response_file.is_file() || changed.contains(&response_file) {
            continue;
        }
        let mut response = read_lines(&response_file)?;
        // Generated files are not under their module's folder.
        let Some(name) = module_of_file(&file, &module_directories).or_else(|| {
            response
                .iter()
                .filter_map(|line| line.strip_prefix('@'))
                .find_map(|shared| module_of_shared_response_file(Path::new(unquote(shared))))
        }) else {
            continue;
        };
        if !lines_by_module.contains_key(&name) {
            let lines =
                precompiled_header_lines(export, &name, &shared_headers, platform, output_dir)?;
            lines_by_module.insert(name.clone(), lines);
        }
        let Some(lines) = lines_by_module.get(&name).filter(|lines| !lines.is_empty()) else {
            continue;
        };
        // After the module's Definitions.h, which the header needs.
        // UnrealBuildTool itself adds a private one to some generated files.
        let missing: Vec<String> = lines
            .iter()
            .filter(|line| !response.contains(line))
            .cloned()
            .collect();
        response.extend(missing);
        fs::write(&response_file, response.join("\n"))
            .with_context(|| format!("writing {}", response_file.display()))?;
        changed.insert(response_file);
    }
    Ok(changed.len())
}

fn module_of_file(file: &str, module_directories: &HashMap<String, &str>) -> Option<String> {
    let mut end = file.len();
    while let Some(slash) = file[..end].rfind('/') {
        if let Some(name) = module_directories.get(&file[..=slash]) {
            return Some(name.to_string());
        }
        end = slash;
    }
    None
}

/// The choice UnrealBuildTool makes in `SetupPrecompiledHeaders`.
fn precompiled_header_lines(
    export: &TargetExport,
    name: &str,
    shared_headers: &SharedHeaders,
    platform: &str,
    output_dir: &Path,
) -> Result<Vec<String>> {
    let Some(module) = export.modules().get(name) else {
        return Ok(Vec::new());
    };
    let (allows_private, allows_shared) = match module.pch_usage.as_str() {
        "UseExplicitOrSharedPCHs" => (true, true),
        "NoSharedPCHs" => (true, false),
        "UseSharedPCHs" => (false, true),
        _ => (false, false),
    };
    if allows_private
        && let Some(header) = &module.private_pch
        && header.is_file()
    {
        return Ok(vec![format!("/FI\"{}\"", forward_slashes(header))]);
    }
    if !allows_shared {
        return Ok(Vec::new());
    }
    let Some((owner, header)) = shared_headers.choose(export, name) else {
        return Ok(Vec::new());
    };
    let Some(owner_module) = export.modules().get(owner) else {
        return Ok(Vec::new());
    };
    // The header is normally compiled with its owner's include paths, and a
    // module that borrows it may not have all of them.
    let includes = output_dir.join(format!("{owner}.Includes.rsp"));
    if !includes.exists() {
        let lines: Vec<String> = module_include_directories(export, owner, owner_module, platform)
            .iter()
            .map(|include| format!("/I \"{}\"", forward_slashes(include)))
            .collect();
        fs::write(&includes, lines.join("\n"))
            .with_context(|| format!("writing {}", includes.display()))?;
    }
    Ok(vec![
        format!("@\"{}\"", forward_slashes(&includes)),
        format!("/FI\"{}\"", forward_slashes(header)),
    ])
}

/// The modules that offer a shared precompiled header, in the order
/// UnrealBuildTool tries them: those that build on the most others first.
struct SharedHeaders<'a> {
    candidates: Vec<SharedHeader<'a>>,
}

struct SharedHeader<'a> {
    owner: &'a str,
    header: &'a Path,
    dependencies: HashSet<&'a str>,
}

impl<'a> SharedHeaders<'a> {
    fn new(export: &'a TargetExport) -> Self {
        let mut candidates: Vec<SharedHeader> = export
            .modules()
            .iter()
            .filter_map(|(name, module)| {
                let header = module.shared_pch.as_deref().filter(|path| path.is_file())?;
                // Engine still reaches UnrealEd through other editor modules, and
                // would then count as building on as many headers as UnrealEd.
                let mut dependencies = precompiled_header_dependencies(export, name, false);
                for circular in &module.circularly_referenced_modules {
                    dependencies.remove(circular.as_str());
                }
                Some(SharedHeader {
                    owner: name,
                    header,
                    dependencies,
                })
            })
            .collect();
        let owners: HashSet<&str> = candidates.iter().map(|shared| shared.owner).collect();
        candidates.sort_by_key(|shared| {
            let priority = shared.dependencies.intersection(&owners).count();
            (std::cmp::Reverse(priority), shared.owner)
        });
        Self { candidates }
    }

    fn choose(&self, export: &TargetExport, module: &str) -> Option<(&'a str, &'a Path)> {
        let dependencies = precompiled_header_dependencies(export, module, true);
        self.candidates
            .iter()
            .find(|shared| {
                dependencies.contains(shared.owner) && !shared.dependencies.contains(module)
            })
            .map(|shared| (shared.owner, shared.header))
    }
}

/// Every module `name` can include from, as `GetAllDependencyModulesForPCH`
/// finds them. Private dependencies count only for `name` itself.
fn precompiled_header_dependencies<'a>(
    export: &'a TargetExport,
    name: &str,
    include_private: bool,
) -> HashSet<&'a str> {
    let mut found = HashSet::new();
    let Some((name, module)) = export.modules().get_key_value(name) else {
        return found;
    };
    let mut queue = VecDeque::from([(name.as_str(), module, include_private)]);
    while let Some((name, module, include_private)) = queue.pop_front() {
        let private = include_private
            .then_some(&module.private_dependency_modules)
            .into_iter()
            .flatten();
        for dependency in module
            .public_dependency_modules
            .iter()
            .chain(&module.public_include_path_modules)
            .chain(private)
        {
            if dependency == name || module.circularly_referenced_modules.contains(dependency) {
                continue;
            }
            if let Some((dependency, module)) = export.modules().get_key_value(dependency)
                && found.insert(dependency.as_str())
            {
                queue.push_back((dependency, module, false));
            }
        }
    }
    found
}

pub(crate) fn forward_slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn copies_response_files_with_real_paths() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("Game");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("Game.Shared.rsp"),
            r#"/I "Z:/UEVFS/Root/Engine/Source""#,
        )
        .unwrap();
        let response_file = project.join("Game.cpp.obj.rsp");
        let build = r#""Z:/UEVFS/Game/Game.cpp"
@"Z:/UEVFS/Game/Game.Shared.rsp"
/Fo"Z:\UEVFS\Game\Game.obj"
/FI"Z:/UEVFS/Game/Definitions.Game.h"
/FI"Z:/UEVFS/Game/Other.h""#;
        fs::write(&response_file, build).unwrap();
        let include = "#include \"SharedDefinitions.Engine.h\"";
        fs::write(project.join("Definitions.Game.h"), include).unwrap();
        fs::write(project.join("SharedDefinitions.Engine.h"), "#define A").unwrap();
        let mut entries = vec![json!({
            "file": "Game.cpp",
            "command": format!("\"cl.exe\" @\"{}\" ", response_file.display()),
        })];
        let roots = [
            (r"Z:\UEVFS\Game".to_string(), project.clone()),
            (r"Z:\UEVFS\Root".to_string(), PathBuf::from("C:/UE")),
        ];

        let response_dir = dir.path().join("copies");
        copy_response_files(&mut entries, &response_dir, &roots).unwrap();
        for file in [
            &response_file,
            &project.join("Definitions.Game.h"),
            &project.join("SharedDefinitions.Engine.h"),
        ] {
            fs::write(file, "rewritten by a build").unwrap();
        }

        let (compiler, copy) = split_command(entries[0]["command"].as_str().unwrap()).unwrap();
        assert_eq!(compiler, "\"cl.exe\"");
        let lines = read_lines(&copy).unwrap();
        let project = forward_slashes(&project);
        assert_eq!(lines[0], format!("\"{project}/Game.cpp\""));
        assert!(lines[2].starts_with(&format!("/Fo\"{project}/Game")));
        let shared = Path::new(unquote(lines[1].strip_prefix('@').unwrap()));
        assert!(shared.starts_with(&response_dir), "{}", shared.display());
        let definitions = Path::new(unquote(lines[3].strip_prefix("/FI").unwrap()));
        assert!(definitions.starts_with(&response_dir));
        assert_eq!(read_lines(definitions).unwrap(), [include]);
        let nested = definitions.with_file_name("SharedDefinitions.Engine.h");
        assert_eq!(read_lines(&nested).unwrap(), ["#define A"]);
        assert_eq!(lines[4], format!("/FI\"{project}/Other.h\""));
        assert_eq!(read_lines(shared).unwrap(), [r#"/I "C:/UE/Engine/Source""#]);
    }

    #[test]
    fn groups_sources_by_size() {
        let dir = tempfile::tempdir().unwrap();
        let sources: Vec<PathBuf> = [200, 100, 200, 500, 10]
            .iter()
            .enumerate()
            .map(|(index, kilobytes)| {
                let path = dir.path().join(format!("{index}.cpp"));
                write(&path, &" ".repeat(kilobytes * 1024));
                path
            })
            .collect();
        let sizes: Vec<usize> = unity_groups(&sources)
            .unwrap()
            .iter()
            .map(Vec::len)
            .collect();
        assert_eq!(sizes, [2, 1, 1, 1], "an oversized file gets its own group");
    }

    #[test]
    fn splits_commands_with_and_without_a_source_file() {
        let expected = Some(("\"cl.exe\"".to_string(), PathBuf::from("C:/My Game/a.rsp")));
        assert_eq!(split_command(r#""cl.exe" @"C:/My Game/a.rsp" "#), expected);
        assert_eq!(
            split_command(r#""cl.exe" @"C:/My Game/a.rsp" "C:/a.cpp""#),
            expected
        );
        assert_eq!(split_command("\"cl.exe\" @C:/My Game/a.rsp"), expected);
        assert_eq!(split_command("cl.exe a.cpp"), None);
    }

    #[test]
    fn merges_the_engine_files_of_a_source_build() {
        let dir = tempfile::tempdir().unwrap();
        let engine_root = dir.path().join("UE");
        let source = engine_root.join("Engine/Source");
        let build = engine_root.join("Engine/Intermediate/Build");
        let compiler = "\"C:/VS/MSVC/14.50.1/bin/cl.exe\"";
        let entry = |path: PathBuf, module: &str, flag: &str| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            write(
                &build.join(format!("{module}/{name}.obj.rsp")),
                &format!(
                    "\"{}\"\n@\"../Intermediate/Build/{module}/{module}.Shared.rsp\"\n/Fo\"{name}.obj\"\n{flag}\n",
                    path.display()
                ),
            );
            json!({
                "file": path.to_string_lossy(),
                "directory": source.to_string_lossy(),
                "command": format!("{compiler} @\"../Intermediate/Build/{module}/{name}.obj.rsp\" "),
            })
        };
        let files = [
            (source.join("Core/B.cpp"), "Core", "/TP"),
            (source.join("Core/A.cpp"), "Core", "/TP"),
            (source.join("Core/Other.cpp"), "Core", "/DOTHER"),
            (source.join("Core/Lib.c"), "Core", "/TP"),
            (build.join("Core/Module.Core.gen.cpp"), "Core", "/TP"),
            (source.join("CQTest/One.cpp"), "CQTest", "/TP"),
            (source.join("CQTest/Two.cpp"), "CQTest", "/TP"),
            (engine_root.join("Samples/Game/Game.cpp"), "Game", "/TP"),
        ];
        let mut entries: Vec<Value> = files
            .into_iter()
            .map(|(path, module, flag)| {
                write(&path, "");
                entry(path, module, flag)
            })
            .collect();
        entries.push(entry(source.join("Core/Missing.gen.cpp"), "Core", "/TP"));

        let output_dir = dir.path().join("merged");
        let merged = merge_source_build_entries(&entries, &engine_root, &output_dir).unwrap();
        let mut groups: Vec<Vec<String>> = merged
            .iter()
            .map(|entry| {
                fs::read_to_string(entry["file"].as_str().unwrap())
                    .unwrap()
                    .lines()
                    .map(|line| {
                        let path = unquote(line.strip_prefix("#include ").unwrap());
                        path.rsplit('/').next().unwrap().to_string()
                    })
                    .collect()
            })
            .collect();
        groups.sort();
        assert_eq!(
            groups,
            [
                vec!["A.cpp", "B.cpp"],
                vec!["Lib.c"],
                vec!["Module.Core.gen.cpp"],
                vec!["One.cpp"],
                vec!["Other.cpp"],
                vec!["Two.cpp"],
            ]
        );

        let core = merged
            .iter()
            .find(|entry| {
                let contents = fs::read_to_string(entry["file"].as_str().unwrap()).unwrap();
                contents.contains("Core/A.cpp")
            })
            .unwrap();
        assert_eq!(core["directory"], json!(source.to_string_lossy()));
        let (_, response_file) = split_command(core["command"].as_str().unwrap()).unwrap();
        let lines = read_lines(&response_file).unwrap();
        assert!(lines[0].starts_with('@') && Path::new(unquote(&lines[0][1..])).is_absolute());
        assert_eq!(
            lines[1..],
            [
                "/TP",
                "/U_MSVC_TRADITIONAL",
                "-fms-compatibility-version=19.50"
            ],
            "neither the source nor the output is left"
        );

        let without_core = merge_source_build_entries(&entries[5..7], &engine_root, &output_dir);
        assert!(
            without_core
                .unwrap()
                .iter()
                .all(|entry| merged.contains(entry)),
            "a module's files keep their names whatever else is indexed"
        );
        let game = merge_source_build_entries(&entries[7..8], &engine_root, &output_dir).unwrap();
        assert!(game.is_empty() && !output_dir.exists());
    }

    #[test]
    fn builds_entries_for_prebuilt_engine_modules() {
        let dir = tempfile::tempdir().unwrap();
        let engine_root = dir.path().join("UE");
        let engine = engine_root.join("Engine");
        let project = dir.path().join("Game");
        let source = engine.join("Source/Runtime");
        let development = engine.join("Intermediate/Build/Win64/x64/UnrealEditor/Development");
        let compiler = "\"C:/VS/MSVC/14.50.1/bin/cl.exe\"";

        write(&source.join("Foo/Foo.Build.cs"), "");
        write(&source.join("Foo/Private/Foo.cpp"), "");
        write(&source.join("Foo/Private/Mac/FooMac.cpp"), "");
        write(&source.join("Foo/Nested/Nested.Build.cs"), "");
        write(&source.join("Foo/Nested/Nested.cpp"), "");
        write(&source.join("Foo/Public/Foo.h"), "");
        write(&source.join("Core/Private/Covered.cpp"), "");
        // Foo borrows Core's shared PCH.
        write(
            &development.join("Foo/Definitions.Foo.h"),
            "#include \"SharedDefinitions.Core.Cpp20.h\"\n",
        );
        write(&development.join("Core/SharedPCH.Core.Cpp20.h"), "");
        std::fs::create_dir_all(engine.join("Intermediate/Build/Win64/UnrealEditor/Inc/Core/UHT"))
            .unwrap();

        let intermediate = project.join("Intermediate");
        write(
            &intermediate.join("Game.Shared.rsp"),
            "/std:c++20\n/d2ExtendedWarningInfo\n/I \".\"\n",
        );
        write(
            &intermediate.join("Game.cpp.obj.rsp"),
            &format!(
                "\"{}\"\n@\"{}\"\n/FI\"Definitions.h\"\n/Fo\"Game.obj\"\n/TP\n",
                project.join("Source/Game.cpp").display(),
                intermediate.join("Game.Shared.rsp").display()
            ),
        );
        let existing = vec![
            json!({
                "file": project.join("Source/Game.cpp").to_string_lossy(),
                "directory": source.to_string_lossy(),
                "command": format!("{compiler} @\"{}\"", intermediate.join("Game.cpp.obj.rsp").display()),
            }),
            json!({ "file": source.join("Core/Private/Covered.cpp").to_string_lossy() }),
        ];
        let export: TargetExport = serde_json::from_value(json!({ "Modules": {
            "Foo": {
                "Directory": source.join("Foo"),
                "Type": "CPlusPlus",
                "PrivateIncludePaths": [source.join("Foo/Private")],
                "PublicDependencyModules": ["Core"],
            },
            "Core": {
                "Directory": source.join("Core"),
                "Type": "CPlusPlus",
                "PublicIncludePaths": [source.join("Core/Public")],
            },
        }}))
        .unwrap();

        let template = CommandTemplate::from_project_entries(&existing, &project).unwrap();
        let response_dir = dir.path().join("rsp");
        let result = engine_entries(
            &export,
            &HashSet::from(["Foo".to_string(), "Core".to_string()]),
            &existing,
            &engine_root,
            "Win64",
            &template,
            &response_dir,
        )
        .unwrap();

        assert_eq!(result.modules, 1, "Core already has entries");
        let files: Vec<&str> = result
            .entries
            .iter()
            .map(|entry| entry["file"].as_str().unwrap())
            .collect();
        assert_eq!(files.len(), 1, "no Mac or nested-module files: {files:?}");
        assert!(files[0].ends_with("Foo/Private/Foo.cpp"));
        assert!(
            result.entries[0]["command"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{compiler} @\""))
        );

        assert_eq!(result.unity_entries.len(), 1);
        let unity = fs::read_to_string(response_dir.join("Module.Foo.1.cpp")).unwrap();
        assert_eq!(unity, format!("#include \"{}\"\n", files[0]));
        assert_eq!(
            result.unity_entries[0]["command"].as_str().unwrap(),
            result.entries[0]["command"].as_str().unwrap().replace(
                files[0],
                &forward_slashes(&response_dir.join("Module.Foo.1.cpp"))
            )
        );

        let response = fs::read_to_string(response_dir.join("Foo.rsp")).unwrap();

        assert!(response.contains("/std:c++20") && response.contains("/TP"));
        assert!(!response.contains("/d2"), "{response}");
        assert!(response.contains("-fms-compatibility-version=19.50"));
        assert!(
            !response.lines().any(|line| line.starts_with("/Fo\""))
                && !response.contains("Game.cpp"),
            "{response}"
        );
        assert!(response.contains("Foo/Private\""));
        assert!(response.contains("Core/Public\""));
        assert!(response.contains("Inc/Core/UHT\""));
        let shared_pch = response.find("SharedPCH.Core.Cpp20.h").expect("shared PCH");
        let definitions = response
            .find("Definitions.Foo.h")
            .expect("Definitions.Foo.h");
        assert!(
            shared_pch < definitions,
            "shared PCH comes first: {response}"
        );
        assert!(
            response.contains("Development/Core\""),
            "the owner's folder is searched: {response}"
        );
    }

    #[test]
    fn adds_the_precompiled_header_a_normal_build_uses() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let engine = root.join("UE");
        let source = engine.join("Engine/Source/Runtime");
        for name in ["Core", "Engine", "UnrealEd"] {
            write(
                &source.join(name).join(format!("Public/{name}SharedPCH.h")),
                "",
            );
        }
        let plugin = root.join("Game/Plugins/Pack/Source");
        write(&plugin.join("Pack/Private/PackPrivatePCH.h"), "");
        let shared = |name: &str, dependencies: Value| {
            json!({
                "Directory": source.join(name),
                "PublicIncludePaths": [source.join(name).join("Public")],
                "PublicDependencyModules": dependencies,
                "CircularlyReferencedModules": if name == "Engine" { json!(["UnrealEd"]) } else { json!([]) },
                "SharedPCH": source.join(name).join(format!("Public/{name}SharedPCH.h")),
            })
        };
        let game = root.join("Game/Source");
        let export: TargetExport = serde_json::from_value(json!({ "Modules": {
            "Core": shared("Core", json!([])),
            "Engine": shared("Engine", json!(["Core", "UnrealEd", "Tools"])),
            "UnrealEd": shared("UnrealEd", json!(["Engine", "Core"])),
            "Tools": {
                "Directory": source.join("Tools"),
                "PublicDependencyModules": ["UnrealEd"],
            },
            // Engine reaches UnrealEd both directly and through Tools, as in Unreal.
            "Game": {
                "Directory": game.join("Game"),
                "PCHUsage": "UseExplicitOrSharedPCHs",
                "PrivateDependencyModules": ["Engine"],
            },
            "Runtime": {
                "Directory": game.join("Runtime"),
                "PCHUsage": "UseSharedPCHs",
                "PublicDependencyModules": ["Core"],
            },
            "Plain": {
                "Directory": game.join("Plain"),
                "PCHUsage": "NoPCHs",
                "PublicDependencyModules": ["Engine"],
            },
            "Pack": {
                "Directory": plugin.join("Pack"),
                "PCHUsage": "UseExplicitOrSharedPCHs",
                "PrivatePCH": plugin.join("Pack/Private/PackPrivatePCH.h"),
                "PublicDependencyModules": ["Engine"],
            },
        }}))
        .unwrap();

        let responses = root.join("responses");
        let definitions = "/FI\"Definitions.h\"";
        let forced_includes = |name: &str, file: PathBuf| {
            let response_file = responses.join(format!("{name}.cpp.obj.rsp"));
            write(
                &response_file,
                &format!("@\"x/0123.{name}.Shared.rsp\"\n{definitions}"),
            );
            let entries = [json!({
                "file": file,
                "command": format!("\"cl.exe\" @\"{}\"", response_file.display()),
            })];
            let output = root.join("pch");
            add_precompiled_headers(&entries, &export, &engine, "Win64", &output).unwrap();
            let lines = read_lines(&response_file).unwrap();
            assert_eq!(lines[1], definitions);
            lines[2..]
                .iter()
                .map(|line| line.rsplit('/').next().unwrap().replace('"', ""))
                .collect::<Vec<_>>()
        };
        let unreal_ed = ["UnrealEd.Includes.rsp", "UnrealEdSharedPCH.h"];
        assert_eq!(forced_includes("Game", game.join("Game/A.cpp")), unreal_ed);
        let includes = fs::read_to_string(root.join("pch/UnrealEd.Includes.rsp")).unwrap();
        assert!(includes.contains("/UnrealEd/Public\""), "{includes}");
        assert!(includes.contains("/Engine/Public\""), "{includes}");
        let generated = root.join("Game/Intermediate/Inc/Game/UHT/A.gen.cpp");
        assert_eq!(forced_includes("Game", generated), unreal_ed);
        assert_eq!(
            forced_includes("Runtime", game.join("Runtime/A.cpp")),
            ["Core.Includes.rsp", "CoreSharedPCH.h"]
        );
        assert_eq!(
            forced_includes("Pack", plugin.join("Pack/A.cpp")),
            ["PackPrivatePCH.h"]
        );
        let none: [&str; 0] = [];
        assert_eq!(forced_includes("Plain", game.join("Plain/A.cpp")), none);
        assert_eq!(forced_includes("Tools", source.join("Tools/A.cpp")), none);
    }
}
