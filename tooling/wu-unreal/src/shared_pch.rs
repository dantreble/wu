#![allow(clippy::disallowed_methods, reason = "tooling is exempt")]

//! Prepares the precompiled headers that project modules share, so that clangd
//! parses each once instead of again for every file it opens.
//!
//! This needs the clangd in `tooling/clangd`. Others ignore the flag added here
//! and parse the header, which every file's command still includes. So does ours
//! when a prepared header is missing, damaged or older than one of its headers.

use crate::engine_database::{
    PRECOMPILED_HEADERS_DIR, forward_slashes, is_per_file_flag, read_lines, split_command, unquote,
};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

const DATABASE_FILE: &str = "compile_commands.json";
const CHECKSUM_EXTENSION: &str = "checksum";

/// A prepared header takes about 260 MB on disk and half a minute to build.
const MINIMUM_FILES: usize = 4;

/// The clangd that is installed next to this program.
pub fn bundled_clangd() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?;
    let clangd = program
        .parent()?
        .join("clangd/bin")
        .join(format!("clangd{}", std::env::consts::EXE_SUFFIX));
    clangd.is_file().then_some(clangd)
}

/// Names one build of clangd, because no other can read the headers it prepares.
pub fn clangd_identity(clangd: &Path) -> Result<String> {
    let metadata = fs::metadata(clangd).with_context(|| format!("reading {}", clangd.display()))?;
    let mut hasher = DefaultHasher::new();
    clangd.hash(&mut hasher);
    metadata.len().hash(&mut hasher);
    metadata.modified()?.hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

struct ResponseFile {
    path: PathBuf,
    compiler: String,
    directory: String,
    lines: Vec<String>,
    /// The shared header's include paths, and the header.
    includes: String,
    header: String,
    /// Flags that a prepared header and its users must agree on.
    flags: Vec<String>,
    definitions: Vec<String>,
}

impl ResponseFile {
    /// `None` for files that build without a shared header.
    fn read(entry: &Value) -> Result<Option<Self>> {
        let text = |key| entry.get(key).and_then(Value::as_str);
        let (Some(command), Some(directory)) = (text("command"), text("directory")) else {
            return Ok(None);
        };
        let Some((compiler, path)) = split_command(command) else {
            return Ok(None);
        };
        if !path.is_file() {
            return Ok(None);
        }
        let lines = read_lines(&path)?;
        let marker = format!("/{PRECOMPILED_HEADERS_DIR}/");
        let Some(position) = lines
            .iter()
            .position(|line| line.starts_with('@') && line.contains(&marker))
        else {
            return Ok(None);
        };
        let Some(header) = lines
            .get(position + 1)
            .and_then(|line| line.strip_prefix("/FI"))
        else {
            return Ok(None);
        };
        let definitions = lines
            .iter()
            .take(position)
            .filter_map(|line| line.strip_prefix("/FI"))
            .map(|path| unquote(path).to_string())
            .collect();
        let flags = lines
            .iter()
            .filter(|line| {
                !line.starts_with('@') && !line.starts_with("/FI") && !is_per_file_flag(line)
            })
            .cloned()
            .collect();
        Ok(Some(Self {
            compiler,
            directory: directory.to_string(),
            includes: lines[position].clone(),
            header: unquote(header).to_string(),
            flags,
            definitions,
            path,
            lines,
        }))
    }
}

/// Files that can use one prepared header.
struct Group {
    files: Vec<ResponseFile>,
    definitions: Vec<Vec<String>>,
    /// What every module in the group defines alike.
    macros: BTreeMap<String, String>,
}

impl Group {
    fn accepts(&self, file: &ResponseFile, macros: &BTreeMap<String, String>) -> bool {
        self.files.first().is_some_and(|first| {
            first.compiler == file.compiler
                && first.includes == file.includes
                && first.header == file.header
                && first.flags == file.flags
        }) && self.macros.iter().all(|(name, value)| {
            macros
                .get(name)
                .is_none_or(|other| other == value || is_module_specific(name))
        })
    }
}

/// Macros that differ between modules by design. Shared headers cannot depend on
/// them, or a normal build could not share these either.
fn is_module_specific(name: &str) -> bool {
    name.ends_with("_API") || name.ends_with("_NAME")
}

fn read_macros(definitions: &[String]) -> Result<BTreeMap<String, String>> {
    let mut macros = BTreeMap::new();
    for path in definitions {
        for line in read_lines(Path::new(path))? {
            if let Some(definition) = line.strip_prefix("#define ") {
                let (name, value) = definition
                    .split_once(char::is_whitespace)
                    .unwrap_or((definition, ""));
                macros.insert(name.to_string(), value.trim().to_string());
            } else if let Some(name) = line.strip_prefix("#undef ") {
                macros.remove(name.trim());
            }
        }
    }
    Ok(macros)
}

fn group_files(entries: &[Value]) -> Result<Vec<Group>> {
    let mut groups: Vec<Group> = Vec::new();
    let mut macros_of: HashMap<Vec<String>, BTreeMap<String, String>> = HashMap::new();
    let mut seen = HashSet::new();
    for entry in entries {
        let Some(file) = ResponseFile::read(entry)? else {
            continue;
        };
        if !seen.insert(file.path.clone()) {
            continue;
        }
        if !macros_of.contains_key(&file.definitions) {
            macros_of.insert(file.definitions.clone(), read_macros(&file.definitions)?);
        }
        let Some(macros) = macros_of.get(&file.definitions) else {
            continue;
        };
        match groups.iter_mut().find(|group| group.accepts(&file, macros)) {
            Some(group) => {
                if !group.definitions.contains(&file.definitions) {
                    group
                        .macros
                        .retain(|name, value| macros.get(name) == Some(value));
                    group.definitions.push(file.definitions.clone());
                }
                group.files.push(file);
            }
            None => groups.push(Group {
                definitions: vec![file.definitions.clone()],
                macros: macros.clone(),
                files: vec![file],
            }),
        }
    }
    groups.retain(|group| group.files.len() >= MINIMUM_FILES);
    Ok(groups)
}

/// Points the files that build with a shared header at a prepared copy, and
/// describes the copies in `output_dir` for [`build`].
pub fn add_to_files(entries: &[Value], output_dir: &Path, clangd: &Path) -> Result<()> {
    fs::create_dir_all(output_dir)?;
    let identity = clangd_identity(clangd)?;
    let mut database = Vec::new();
    for group in group_files(entries)? {
        let Some(first) = group.files.first() else {
            continue;
        };
        let mut source = String::from("#pragma once\n");
        for (name, value) in &group.macros {
            writeln!(source, "#define {name} {value}")?;
        }
        writeln!(source, "#include \"{}\"", first.header)?;

        // The first module's include paths come first, as in its own files: they
        // hold the compiler's and the Windows SDK's.
        let mut lines: Vec<String> = first
            .lines
            .iter()
            .filter(|line| line.starts_with('@'))
            .cloned()
            .collect();
        lines.extend(first.flags.iter().cloned());

        let mut hasher = DefaultHasher::new();
        (&identity, &first.compiler, &source, &lines).hash(&mut hasher);
        let name = format!("{:016x}", hasher.finish());
        let header = output_dir.join(format!("{name}.h"));
        // Rewriting it would make the prepared copy look out of date.
        write_if_changed(&header, &source)?;
        let response_file = output_dir.join(format!("{name}.rsp"));
        write_if_changed(&response_file, &lines.join("\n"))?;
        let prepared = forward_slashes(&output_dir.join(format!("{name}.pch")));
        let header = forward_slashes(&header);
        database.push(json!({
            "file": header,
            "directory": first.directory,
            "command": format!(
                "{} @\"{}\" \"{header}\"",
                first.compiler,
                forward_slashes(&response_file)
            ),
            "output": prepared,
        }));
        for file in &group.files {
            let mut lines = file.lines.clone();
            lines.push(format!("-Xclang -include-pch -Xclang \"{prepared}\""));
            fs::write(&file.path, lines.join("\n"))
                .with_context(|| format!("writing {}", file.path.display()))?;
        }
    }
    let path = output_dir.join(DATABASE_FILE);
    fs::write(&path, serde_json::to_string_pretty(&database)?)
        .with_context(|| format!("writing {}", path.display()))
}

fn write_if_changed(path: &Path, contents: &str) -> Result<()> {
    if fs::read_to_string(path).is_ok_and(|existing| existing == contents) {
        return Ok(());
    }
    fs::write(path, contents).with_context(|| format!("writing {}", path.display()))
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
}

fn checksum(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = DefaultHasher::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let length = file
            .read(&mut buffer)
            .with_context(|| format!("reading {}", path.display()))?;
        if length == 0 {
            return Ok(format!("{:016x}", hasher.finish()));
        }
        hasher.write(buffer.get(..length).unwrap_or_default());
    }
}

/// clangd trusts the contents of a prepared header, and crashes on damaged ones.
fn is_intact(prepared: &Path) -> bool {
    fs::read_to_string(prepared.with_extension(CHECKSUM_EXTENSION))
        .is_ok_and(|expected| checksum(prepared).is_ok_and(|actual| actual == expected))
}

/// Builds the prepared headers that are missing or out of date, and deletes those
/// no file uses any more.
pub fn build(output_dir: &Path, clangd: &Path, log: impl Fn(&str)) -> Result<()> {
    let path = output_dir.join(DATABASE_FILE);
    let database: Vec<Value> = match fs::read_to_string(&path) {
        Ok(contents) => serde_json::from_str(&contents)
            .with_context(|| format!("parsing {}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut used = HashSet::new();
    for entry in &database {
        let (Some(header), Some(prepared)) = (
            entry.get("file").and_then(Value::as_str),
            entry.get("output").and_then(Value::as_str),
        ) else {
            continue;
        };
        used.extend(Path::new(header).file_stem().map(|stem| stem.to_owned()));
        let prepared = Path::new(prepared);
        if prepared.is_file() && !is_intact(prepared) {
            log("clangd's prepared header is damaged, preparing it again");
            fs::remove_file(prepared)
                .with_context(|| format!("deleting {}", prepared.display()))?;
        }
        let previous = modified(prepared);
        if previous.is_none() {
            log("Preparing Unreal's shared header for clangd, which takes about a minute…");
        }
        let output = Command::new(clangd)
            .arg(format!("--check={header}"))
            .arg(format!("--check-build-pch={}", prepared.display()))
            .arg(format!("--compile-commands-dir={}", output_dir.display()))
            .arg("--log=error")
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("running {}", clangd.display()))?;
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr);
            let message: Vec<&str> = message.lines().take(5).collect();
            bail!(
                "clangd could not prepare {header} ({}): {}",
                output.status,
                message.join("\n")
            );
        }
        if modified(prepared) != previous {
            let path = prepared.with_extension(CHECKSUM_EXTENSION);
            fs::write(&path, checksum(prepared)?)
                .with_context(|| format!("writing {}", path.display()))?;
        }
    }
    for entry in fs::read_dir(output_dir)? {
        let path = entry?.path();
        if path.file_name().is_some_and(|name| name != DATABASE_FILE)
            && path.file_stem().is_some_and(|stem| !used.contains(stem))
            && let Err(error) = fs::remove_file(&path)
        {
            // Windows keeps files that a running clangd has open.
            log(&format!("Could not delete {}: {error}", path.display()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
        entries: Vec<Value>,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                entries: Vec::new(),
            }
        }

        fn add_module(&mut self, name: &str, files: usize, flag: &str, definitions: &str) {
            let root = self.dir.path();
            let definitions_file = root.join(format!("{name}.Definitions.h"));
            fs::write(
                &definitions_file,
                format!("#pragma once\n#define UE_MODULE_NAME \"{name}\"\n{definitions}"),
            )
            .unwrap();
            for index in 0..files {
                let path = root.join(format!("{name}{index}.rsp"));
                let lines = [
                    format!("\"{name}{index}.cpp\""),
                    format!("@\"{name}.Shared.rsp\""),
                    format!("/FI\"{}\"", definitions_file.display()),
                    format!("/Fo\"{name}{index}.obj\""),
                    flag.to_string(),
                    format!("@\"x/{PRECOMPILED_HEADERS_DIR}/UnrealEd.Includes.rsp\""),
                    "/FI\"UE/UnrealEdSharedPCH.h\"".to_string(),
                ];
                fs::write(&path, lines.join("\n")).unwrap();
                self.entries.push(json!({
                    "file": format!("{name}{index}.cpp"),
                    "directory": "UE",
                    "command": format!("\"cl.exe\" @\"{}\"", path.display()),
                }));
            }
        }

        fn prepared_header(&self, name: &str) -> Option<String> {
            let lines = read_lines(&self.dir.path().join(name)).unwrap();
            let path = lines
                .last()?
                .strip_prefix("-Xclang -include-pch -Xclang ")?;
            Some(unquote(path).to_string())
        }
    }

    #[test]
    fn modules_with_the_same_flags_share_a_header() {
        let mut fixture = Fixture::new();
        fixture.add_module(
            "Game",
            3,
            "/std:c++20",
            "#define WITH_EDITOR 1\n#define A 1\n",
        );
        fixture.add_module(
            "Pack",
            2,
            "/std:c++20",
            "#define WITH_EDITOR 1\n#define B 1\n",
        );
        fixture.add_module("Other", 4, "/std:c++20", "#define WITH_EDITOR 0\n");
        fixture.add_module("Small", 1, "/std:c++17", "#define WITH_EDITOR 1\n");
        let output = fixture.dir.path().join("prepared");
        let clangd = fixture.dir.path().join("clangd");
        fs::write(&clangd, "").unwrap();
        add_to_files(&fixture.entries, &output, &clangd).unwrap();

        let game = fixture.prepared_header("Game0.rsp").unwrap();
        assert_eq!(fixture.prepared_header("Pack1.rsp").unwrap(), game);
        assert_ne!(fixture.prepared_header("Other0.rsp").unwrap(), game);
        assert_eq!(fixture.prepared_header("Small0.rsp"), None);

        let header = Path::new(&game).with_extension("h");
        assert_eq!(
            fs::read_to_string(&header).unwrap(),
            "#pragma once\n#define WITH_EDITOR 1\n#include \"UE/UnrealEdSharedPCH.h\"\n"
        );
        assert_eq!(
            read_lines(&header.with_extension("rsp")).unwrap(),
            [
                "@\"Game.Shared.rsp\"",
                "@\"x/precompiled-headers/UnrealEd.Includes.rsp\"",
                "/std:c++20"
            ]
        );
        let database: Vec<Value> =
            serde_json::from_str(&fs::read_to_string(output.join(DATABASE_FILE)).unwrap()).unwrap();
        assert_eq!(database.len(), 2);
        assert_eq!(database[0]["output"], json!(game));
    }

    #[test]
    fn notices_damaged_headers() {
        let dir = tempfile::tempdir().unwrap();
        let prepared = dir.path().join("1.pch");
        fs::write(&prepared, vec![1; 3 << 20]).unwrap();
        assert!(!is_intact(&prepared));
        fs::write(
            prepared.with_extension(CHECKSUM_EXTENSION),
            checksum(&prepared).unwrap(),
        )
        .unwrap();
        assert!(is_intact(&prepared));

        let mut contents = fs::read(&prepared).unwrap();
        contents[2 << 20] = 0;
        fs::write(&prepared, contents).unwrap();
        assert!(!is_intact(&prepared));
    }

    #[cfg(unix)]
    #[test]
    fn builds_headers_and_deletes_unused_ones() {
        use std::os::unix::fs::PermissionsExt as _;
        let mut fixture = Fixture::new();
        fixture.add_module("Game", 4, "/std:c++20", "");
        let output = fixture.dir.path().join("prepared");
        let clangd = fixture.dir.path().join("clangd");
        fs::write(
            &clangd,
            "#!/bin/sh\nfor a; do case $a in --check-build-pch=*) echo > \"${a#*=}\";; esac; done\n",
        )
        .unwrap();
        fs::set_permissions(&clangd, fs::Permissions::from_mode(0o755)).unwrap();
        add_to_files(&fixture.entries, &output, &clangd).unwrap();
        fs::write(output.join("old.pch"), "").unwrap();
        build(&output, &clangd, |_| {}).unwrap();
        assert!(Path::new(&fixture.prepared_header("Game0.rsp").unwrap()).is_file());
        assert!(!output.join("old.pch").exists());

        fs::write(&clangd, "#!/bin/sh\necho no such option >&2\nexit 1\n").unwrap();
        let error = build(&output, &clangd, |_| {}).unwrap_err().to_string();
        assert!(error.contains("no such option"), "{error}");
    }
}
