//! Reading `.uproject` descriptors and discovering build targets.

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ProjectDescriptor {
    #[serde(default)]
    pub engine_association: String,
    #[serde(default)]
    /// Only the count matters: any module means a C++ project.
    pub modules: Vec<serde_json::Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind {
    Game,
    Editor,
    Client,
    Server,
    Program,
}

impl TargetKind {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "Game" => Self::Game,
            "Editor" => Self::Editor,
            "Client" => Self::Client,
            "Server" => Self::Server,
            "Program" => Self::Program,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub kind: TargetKind,
}

#[derive(Debug)]
pub struct Project {
    /// Absolute path to the `.uproject` file.
    pub uproject: PathBuf,
    /// Directory that contains the `.uproject` file.
    pub dir: PathBuf,
    /// Project name (the `.uproject` file stem).
    pub name: String,
    pub descriptor: ProjectDescriptor,
    /// Targets declared by `Source/*.Target.cs`. Empty for Blueprint-only projects.
    pub targets: Vec<Target>,
}

impl Project {
    /// Loads a project from a `.uproject` path, or from a directory containing exactly one.
    pub fn locate(path: &Path) -> Result<Self> {
        let path = absolute(path)?;
        let uproject = if path.is_dir() {
            find_uproject_in(&path)?
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("uproject"))
        {
            path
        } else {
            bail!(
                "{} is neither a .uproject file nor a directory",
                path.display()
            );
        };

        let contents = fs::read_to_string(&uproject)
            .with_context(|| format!("reading {}", uproject.display()))?;
        let descriptor = parse_descriptor(&contents)
            .with_context(|| format!("parsing {}", uproject.display()))?;
        let dir = uproject
            .parent()
            .context("project file has no parent directory")?
            .to_path_buf();
        let name = uproject
            .file_stem()
            .context("project file has no name")?
            .to_string_lossy()
            .into_owned();
        let targets = discover_targets(&dir.join("Source"));

        Ok(Self {
            uproject,
            dir,
            name,
            descriptor,
            targets,
        })
    }

    pub fn is_code_project(&self) -> bool {
        !self.targets.is_empty() || !self.descriptor.modules.is_empty()
    }

    pub fn editor_target(&self) -> Option<&Target> {
        self.targets
            .iter()
            .find(|target| target.kind == TargetKind::Editor)
    }

    /// Files whose modification makes the compile database stale.
    pub fn build_inputs(&self) -> Vec<PathBuf> {
        let mut inputs = vec![self.uproject.clone()];
        collect_build_scripts(&self.dir.join("Source"), &mut inputs);
        collect_build_scripts(&self.dir.join("Plugins"), &mut inputs);
        inputs
    }
}

pub fn parse_descriptor(contents: &str) -> Result<ProjectDescriptor> {
    // Descriptors are JSON, but hand-edited ones sometimes carry trailing commas.
    Ok(serde_json_lenient::from_str(contents)?)
}

fn absolute(path: &Path) -> Result<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(dunce_canonicalize(&path).unwrap_or(path))
}

/// `fs::canonicalize` on Windows yields `\\?\` paths, which Unreal's batch files reject.
pub fn dunce_canonicalize(path: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(path).ok()?;
    let text = canonical.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => Some(PathBuf::from(rest)),
        _ => Some(canonical),
    }
}

fn find_uproject_in(dir: &Path) -> Result<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("uproject"))
        })
        .collect();
    found.sort();
    match found.len() {
        0 => bail!("no .uproject file in {}", dir.display()),
        1 => Ok(found.remove(0)),
        _ => bail!(
            "several .uproject files in {}; pass one explicitly: {}",
            dir.display(),
            found
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn discover_targets(source_dir: &Path) -> Vec<Target> {
    let Ok(entries) = fs::read_dir(source_dir) else {
        return Vec::new();
    };
    let mut targets: Vec<Target> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter_map(|path| {
            let file_name = path.file_name()?.to_str()?;
            let name = file_name.strip_suffix(".Target.cs")?.to_string();
            let contents = fs::read_to_string(&path).ok()?;
            let kind = parse_target_kind(&contents).unwrap_or(TargetKind::Game);
            Some(Target { name, kind })
        })
        .collect();
    targets.sort_by(|a, b| a.name.cmp(&b.name));
    targets
}

/// Finds `Type = TargetType.Editor;` in a `*.Target.cs` file.
pub fn parse_target_kind(contents: &str) -> Option<TargetKind> {
    let mut rest = contents;
    while let Some(index) = rest.find("TargetType.") {
        let before = &rest[..index];
        let after = &rest[index + "TargetType.".len()..];
        let word: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        // Only accept assignments to `Type`, not e.g. comparisons in helper code.
        let assigns_type = before
            .trim_end()
            .strip_suffix('=')
            .is_some_and(|lhs| lhs.trim_end().ends_with("Type"));
        if assigns_type && let Some(kind) = TargetKind::parse(&word) {
            return Some(kind);
        }
        rest = after;
    }
    None
}

fn collect_build_scripts(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let skip = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    matches!(name, "Binaries" | "Intermediate" | "Content" | "Resources")
                });
            if !skip {
                collect_build_scripts(&path, out);
            }
        } else if let Some(name) = path.file_name().and_then(|name| name.to_str())
            && (name.ends_with(".Build.cs")
                || name.ends_with(".Target.cs")
                || name.ends_with(".uplugin"))
        {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_target_kind() {
        let source = r#"
            public class ShooterEditorTarget : TargetRules
            {
                public ShooterEditorTarget(TargetInfo Target) : base(Target)
                {
                    Type = TargetType.Editor;
                    DefaultBuildSettings = BuildSettingsVersion.V5;
                }
            }
        "#;
        assert_eq!(parse_target_kind(source), Some(TargetKind::Editor));
        assert_eq!(
            parse_target_kind("if (Target.Type == TargetType.Server) {}\nType = TargetType.Game;"),
            Some(TargetKind::Game)
        );
        assert_eq!(parse_target_kind("// nothing"), None);
    }

    #[test]
    fn parses_descriptor_with_trailing_commas() {
        let descriptor = parse_descriptor(
            r#"{
                "FileVersion": 3,
                "EngineAssociation": "5.4",
                "Modules": [{ "Name": "Shooter", "Type": "Runtime", },],
            }"#,
        )
        .unwrap();
        assert_eq!(descriptor.engine_association, "5.4");
        assert_eq!(descriptor.modules.len(), 1);
    }

    #[test]
    fn locates_project_and_targets() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("Shooter.uproject"),
            r#"{"EngineAssociation": "5.4", "Modules": [{"Name": "Shooter"}]}"#,
        )
        .unwrap();
        fs::create_dir(dir.path().join("Source")).unwrap();
        fs::write(
            dir.path().join("Source/Shooter.Target.cs"),
            "Type = TargetType.Game;",
        )
        .unwrap();
        fs::write(
            dir.path().join("Source/ShooterEditor.Target.cs"),
            "Type = TargetType.Editor;",
        )
        .unwrap();

        let project = Project::locate(dir.path()).unwrap();
        assert_eq!(project.name, "Shooter");
        assert_eq!(project.targets.len(), 2);
        assert_eq!(project.editor_target().unwrap().name, "ShooterEditor");
        assert!(project.is_code_project());
    }
}
