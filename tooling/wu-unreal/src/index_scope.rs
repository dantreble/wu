//! Choosing which translation units clangd indexes, using the module graph
//! UnrealBuildTool exports with `-Mode=JsonExport`.

use anyhow::{Context as _, Result};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum IndexScope {
    /// Your modules, plus every engine and plugin module whose API they can
    /// see: direct dependencies, then public dependencies of those.
    #[default]
    Dependencies,
    /// Only the project's own source and plugins. Engine headers are still
    /// indexed through includes, but not engine .cpp files.
    Project,
    /// Everything the editor target builds.
    Target,
}

impl IndexScope {
    pub fn name(self) -> &'static str {
        match self {
            Self::Dependencies => "dependencies",
            Self::Project => "project",
            Self::Target => "target",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct TargetExport {
    #[serde(default)]
    modules: HashMap<String, ModuleExport>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ModuleExport {
    #[serde(default)]
    pub directory: String,
    /// `CPlusPlus` for modules with sources, `External` for prebuilt libraries.
    #[serde(default)]
    pub r#type: String,
    #[serde(default)]
    pub public_dependency_modules: Vec<String>,
    #[serde(default)]
    pub private_dependency_modules: Vec<String>,
    #[serde(default)]
    pub public_include_path_modules: Vec<String>,
    #[serde(default)]
    pub private_include_path_modules: Vec<String>,
    #[serde(default)]
    pub public_include_paths: Vec<String>,
    #[serde(default)]
    pub public_system_include_paths: Vec<String>,
    #[serde(default)]
    pub internal_include_paths: Vec<String>,
    #[serde(default)]
    pub private_include_paths: Vec<String>,
    /// Dependencies that depend on this module in turn. UnrealBuildTool does
    /// not follow these when it looks for a shared precompiled header.
    #[serde(default)]
    pub circularly_referenced_modules: Vec<String>,
    #[serde(default, rename = "PCHUsage")]
    pub pch_usage: String,
    #[serde(default, rename = "PrivatePCH")]
    pub private_pch: Option<PathBuf>,
    /// Set on the few engine modules whose header other modules build with.
    #[serde(default, rename = "SharedPCH")]
    pub shared_pch: Option<PathBuf>,
}

impl TargetExport {
    pub fn load(path: &Path) -> Result<Self> {
        let contents =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&contents).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn modules(&self) -> &HashMap<String, ModuleExport> {
        &self.modules
    }

    /// Modules visible from the project's own modules. Private dependencies
    /// are followed only one step: a module's private dependencies are
    /// implementation details its users cannot call.
    pub fn visible_module_names(&self, project_dir: &Path) -> HashSet<String> {
        let project_prefix = normalize_dir(&project_dir.to_string_lossy());
        let mut visible: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<&str> = VecDeque::new();

        for (name, module) in &self.modules {
            if normalize_dir(&module.directory).starts_with(&project_prefix) {
                visible.insert(name.clone());
                queue.extend(
                    module
                        .public_dependency_modules
                        .iter()
                        .chain(&module.private_dependency_modules)
                        .map(String::as_str),
                );
            }
        }
        while let Some(name) = queue.pop_front() {
            if !visible.insert(name.to_string()) {
                continue;
            }
            if let Some(module) = self.modules.get(name) {
                queue.extend(module.public_dependency_modules.iter().map(String::as_str));
            }
        }
        visible
    }

    pub fn visible_module_directories(&self, project_dir: &Path) -> Vec<String> {
        let mut directories: Vec<String> = self
            .visible_module_names(project_dir)
            .iter()
            .filter_map(|name| self.modules.get(name))
            .filter(|module| !module.directory.is_empty())
            .map(|module| normalize_dir(&module.directory))
            .collect();
        directories.sort();
        directories.dedup();
        directories
    }
}

/// Keeps database entries whose file lies under one of `directories`.
pub fn filter_entries(entries: Vec<Value>, directories: &[String]) -> Vec<Value> {
    entries
        .into_iter()
        .filter(|entry| {
            entry
                .get("file")
                .and_then(Value::as_str)
                .map(normalize_path)
                .is_some_and(|file| directories.iter().any(|dir| file.starts_with(dir)))
        })
        .collect()
}

pub fn normalize_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path
    }
}

/// Normalized with a trailing slash, so `Source/Foo/` does not match `Source/FooBar`.
pub fn normalize_dir(path: &str) -> String {
    let mut dir = normalize_path(path);
    if !dir.ends_with('/') {
        dir.push('/');
    }
    dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn export() -> TargetExport {
        serde_json::from_value(json!({
            "Name": "GameEditor",
            "Modules": {
                "Game": {
                    "Directory": "/p/Game/Source/Game",
                    "PublicDependencyModules": ["Engine"],
                    "PrivateDependencyModules": ["UMG"],
                },
                "Engine": {
                    "Directory": "/e/Engine/Source/Runtime/Engine",
                    "PublicDependencyModules": ["Core"],
                    "PrivateDependencyModules": ["Renderer"],
                },
                "UMG": {
                    "Directory": "/e/Engine/Source/Runtime/UMG",
                    "PublicDependencyModules": ["Slate"],
                    "PrivateDependencyModules": ["MovieScene"],
                },
                "Core": { "Directory": "/e/Engine/Source/Runtime/Core" },
                "Slate": { "Directory": "/e/Engine/Source/Runtime/Slate" },
                "Renderer": { "Directory": "/e/Engine/Source/Runtime/Renderer" },
                "MovieScene": { "Directory": "/e/Engine/Source/Runtime/MovieScene" },
                "Paper2D": { "Directory": "/e/Engine/Plugins/2D/Paper2D/Source/Paper2D" },
            }
        }))
        .unwrap()
    }

    #[test]
    fn follows_direct_then_public_dependencies() {
        let directories = export().visible_module_directories(Path::new("/p/Game"));
        let names: Vec<String> = directories
            .iter()
            .map(|dir| {
                dir.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_lowercase()
            })
            .collect();
        // Not Renderer or MovieScene (private deps of deps), nor unrelated Paper2D.
        assert_eq!(names, vec!["core", "engine", "slate", "umg", "game"]);
    }

    #[test]
    fn filters_entries_by_directory_prefix() {
        let entries = vec![
            json!({ "file": "/e/Engine/Source/Runtime/Core/Private/A.cpp" }),
            json!({ "file": "/e/Engine/Source/Runtime/CoreUObject/Private/B.cpp" }),
            json!({ "file": "/p/Game/Source/Game/C.cpp" }),
        ];
        let kept = filter_entries(
            entries,
            &[
                normalize_dir("/e/Engine/Source/Runtime/Core"),
                normalize_dir("/p/Game"),
            ],
        );
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[1]["file"], "/p/Game/Source/Game/C.cpp");
    }

    #[cfg(windows)]
    #[test]
    fn matches_windows_paths_case_insensitively() {
        let kept = filter_entries(
            vec![json!({ "file": "E:/Carousel/Engine/Source/Runtime/Core/A.cpp" })],
            &[normalize_dir(r"e:\carousel\engine\source\runtime\core")],
        );
        assert_eq!(kept.len(), 1);
    }
}
