//! Finding the Unreal Engine install a project belongs to, the way
//! UnrealVersionSelector does: launcher installs by version, source builds by GUID.

use crate::project::{Project, dunce_canonicalize};
use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Win64,
    Mac,
    Linux,
}

impl Platform {
    pub fn host() -> Self {
        if cfg!(target_os = "windows") {
            Self::Win64
        } else if cfg!(target_os = "macos") {
            Self::Mac
        } else {
            Self::Linux
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Win64 => "Win64",
            Self::Mac => "Mac",
            Self::Linux => "Linux",
        }
    }

    /// Name of the platform's editor config folder under `Saved/Config`.
    pub fn editor_config_dir(self) -> &'static str {
        match self {
            Self::Win64 => "WindowsEditor",
            Self::Mac => "MacEditor",
            Self::Linux => "LinuxEditor",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Engine {
    /// The directory that contains `Engine/`.
    pub root: PathBuf,
    pub major: u32,
    pub minor: u32,
    /// True for engines built from source (GUID association or in-tree projects).
    pub is_source_build: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct BuildVersion {
    major_version: u32,
    minor_version: u32,
}

impl Engine {
    pub fn at(root: &Path) -> Result<Self> {
        let root = dunce_canonicalize(root).unwrap_or_else(|| root.to_path_buf());
        let version_file = root.join("Engine/Build/Build.version");
        let contents = fs::read_to_string(&version_file).with_context(|| {
            format!(
                "{} does not look like an Unreal Engine root (no Engine/Build/Build.version)",
                root.display()
            )
        })?;
        let version: BuildVersion = serde_json_lenient::from_str(&contents)
            .with_context(|| format!("parsing {}", version_file.display()))?;
        // Launcher installs ship `InstalledBuild.txt`; source builds do not.
        let is_source_build = !root.join("Engine/Build/InstalledBuild.txt").exists();
        Ok(Self {
            root,
            major: version.major_version,
            minor: version.minor_version,
            is_source_build,
        })
    }

    pub fn version(&self) -> String {
        format!("{}.{}", self.major, self.minor)
    }

    fn batch_dir(&self, platform: Platform) -> PathBuf {
        let dir = self.root.join("Engine/Build/BatchFiles");
        match platform {
            Platform::Win64 => dir,
            Platform::Mac => dir.join("Mac"),
            Platform::Linux => dir.join("Linux"),
        }
    }

    pub fn build_script(&self, platform: Platform) -> PathBuf {
        match platform {
            Platform::Win64 => self.batch_dir(platform).join("Build.bat"),
            _ => self.batch_dir(platform).join("Build.sh"),
        }
    }

    pub fn run_uat(&self, platform: Platform) -> PathBuf {
        let dir = self.root.join("Engine/Build/BatchFiles");
        match platform {
            Platform::Win64 => dir.join("RunUAT.bat"),
            _ => dir.join("RunUAT.sh"),
        }
    }

    /// The editor to run for a configuration. In Unreal Engine 5, DebugGame has its
    /// own executable, which is what makes it load the project's DebugGame modules.
    pub fn editor_executable(&self, platform: Platform, configuration: &str) -> PathBuf {
        let base = if self.major >= 5 {
            "UnrealEditor"
        } else {
            "UE4Editor"
        };
        let name = if configuration == "Debug"
            || configuration == "DebugGame" && !self.debug_game_is_an_argument()
        {
            format!("{base}-{}-{configuration}", platform.name())
        } else {
            base.to_string()
        };
        let binaries = self.root.join("Engine/Binaries").join(platform.name());
        match platform {
            Platform::Win64 => binaries.join(format!("{name}.exe")),
            Platform::Mac => binaries.join(format!("{name}.app/Contents/MacOS/{name}")),
            Platform::Linux => binaries.join(name),
        }
    }

    /// The editor that prints its log to the terminal and returns an exit code there.
    pub fn console_editor_executable(&self, platform: Platform, configuration: &str) -> PathBuf {
        let editor = self.editor_executable(platform, configuration);
        match (platform, editor.file_stem()) {
            (Platform::Win64, Some(name)) => {
                editor.with_file_name(format!("{}-Cmd.exe", name.to_string_lossy()))
            }
            _ => editor,
        }
    }

    /// Unreal Engine 4 runs DebugGame as the Development editor with `-debug`.
    pub fn debug_game_is_an_argument(&self) -> bool {
        self.major < 5
    }

    /// Editor configurations available for this engine.
    pub fn editor_configurations(&self) -> &'static [&'static str] {
        if self.is_source_build {
            &["Development", "DebugGame", "Debug"]
        } else {
            &["Development", "DebugGame"]
        }
    }

    pub fn game_configurations(&self) -> &'static [&'static str] {
        if self.is_source_build {
            &["Development", "DebugGame", "Shipping", "Test", "Debug"]
        } else {
            &["Development", "DebugGame", "Shipping"]
        }
    }
}

/// Resolves the engine for `project`. `override_root` (from `--engine` or
/// `WU_UNREAL_ENGINE`) wins over everything else.
pub fn resolve(project: &Project, override_root: Option<&Path>) -> Result<Engine> {
    if let Some(root) = override_root {
        return Engine::at(root);
    }
    if let Some(root) = std::env::var_os("WU_UNREAL_ENGINE") {
        return Engine::at(Path::new(&root));
    }

    let association = project.descriptor.engine_association.trim();
    if association.is_empty() {
        // Projects inside an engine tree (e.g. `UE5/Samples/Foo/Foo.uproject`) leave this blank.
        return find_enclosing_engine(&project.dir).with_context(|| {
            format!(
                "{} has no EngineAssociation and is not inside an engine source tree; pass --engine",
                project.uproject.display()
            )
        });
    }

    if looks_like_path(association) {
        let path = project.dir.join(association);
        return Engine::at(&path);
    }

    let mut tried = Vec::new();
    for candidate in candidates_for_association(association) {
        if candidate.join("Engine/Build/Build.version").exists() {
            return Engine::at(&candidate);
        }
        tried.push(candidate);
    }

    if tried.is_empty() {
        bail!(
            "could not find an installed engine for EngineAssociation \"{association}\"; pass --engine <path>"
        );
    }
    bail!(
        "no engine found for EngineAssociation \"{association}\" (looked in {}); pass --engine <path>",
        tried
            .iter()
            .map(|path| path_string(path))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// The first existing engine root registered for ssociation.
pub fn find_by_association(association: &str) -> Option<PathBuf> {
    candidates_for_association(association)
        .into_iter()
        .find(|candidate| candidate.join("Engine/Build/Build.version").exists())
}

fn path_string(path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) {
        text.replace('/', "\\")
    } else {
        text
    }
}

fn looks_like_path(association: &str) -> bool {
    association.contains('/') || association.contains('\\') || association.starts_with('.')
}

fn find_enclosing_engine(dir: &Path) -> Result<Engine> {
    let mut current = Some(dir);
    while let Some(dir) = current {
        if dir.join("Engine/Build/Build.version").exists() {
            return Engine::at(dir);
        }
        current = dir.parent();
    }
    bail!("no enclosing engine")
}

/// Every place an engine with this association could live, most specific first.
fn candidates_for_association(association: &str) -> Vec<PathBuf> {
    let mut candidates = registered_source_builds()
        .into_iter()
        .filter(|(id, _)| id.eq_ignore_ascii_case(association))
        .map(|(_, path)| path)
        .collect::<Vec<_>>();
    candidates.extend(launcher_installs(association));
    candidates
}

/// Source builds registered by UnrealVersionSelector: GUID (or custom name) -> root.
pub fn registered_source_builds() -> Vec<(String, PathBuf)> {
    #[cfg(windows)]
    {
        let Ok(key) =
            windows_registry::CURRENT_USER.open(r"Software\Epic Games\Unreal Engine\Builds")
        else {
            return Vec::new();
        };
        let Ok(values) = key.values() else {
            return Vec::new();
        };
        values
            .filter_map(|(name, value)| {
                let path: String = value.try_into().ok()?;
                Some((name, PathBuf::from(path)))
            })
            .collect()
    }
    #[cfg(not(windows))]
    {
        let Some(ini) = install_ini_path() else {
            return Vec::new();
        };
        fs::read_to_string(ini)
            .map(|contents| parse_install_ini(&contents))
            .unwrap_or_default()
    }
}

#[cfg(not(windows))]
fn install_ini_path() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        dirs::home_dir()
            .map(|home| home.join("Library/Application Support/Epic/UnrealEngine/Install.ini"))
    } else {
        dirs::config_dir().map(|config| config.join("Epic/UnrealEngine/Install.ini"))
    }
}

/// Parses the `[Installations]` section of `Install.ini` (macOS and Linux).
#[cfg_attr(windows, allow(dead_code))]
fn parse_install_ini(contents: &str) -> Vec<(String, PathBuf)> {
    let mut in_section = false;
    let mut result = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line.eq_ignore_ascii_case("[Installations]");
        } else if in_section && let Some((key, value)) = line.split_once('=') {
            result.push((key.trim().to_string(), PathBuf::from(value.trim())));
        }
    }
    result
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LauncherInstalled {
    #[serde(default)]
    installation_list: Vec<LauncherInstallation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LauncherInstallation {
    install_location: String,
    app_name: String,
}

/// Epic Games Launcher installs of `UE_<version>`.
fn launcher_installs(version: &str) -> Vec<PathBuf> {
    let app_name = format!("UE_{version}");
    let mut result = Vec::new();

    if let Some(dat) = launcher_installed_dat()
        && let Ok(contents) = fs::read_to_string(dat)
        && let Ok(installed) = serde_json_lenient::from_str::<LauncherInstalled>(&contents)
    {
        result.extend(
            installed
                .installation_list
                .into_iter()
                .filter(|install| install.app_name.eq_ignore_ascii_case(&app_name))
                .map(|install| PathBuf::from(install.install_location)),
        );
    }

    #[cfg(windows)]
    if let Ok(key) =
        windows_registry::LOCAL_MACHINE.open(format!(r"SOFTWARE\EpicGames\Unreal Engine\{version}"))
        && let Ok(dir) = key.get_string("InstalledDirectory")
    {
        result.push(PathBuf::from(dir));
    }

    // Default locations, for launchers whose manifest was wiped.
    if cfg!(windows) {
        for base in [
            "C:/Program Files/Epic Games",
            "D:/Program Files/Epic Games",
            "D:/Epic Games",
        ] {
            result.push(Path::new(base).join(&app_name));
        }
    } else if cfg!(target_os = "macos") {
        result.push(Path::new("/Users/Shared/Epic Games").join(&app_name));
    }

    result
}

fn launcher_installed_dat() -> Option<PathBuf> {
    if cfg!(windows) {
        let program_data =
            std::env::var_os("PROGRAMDATA").unwrap_or_else(|| "C:\\ProgramData".into());
        Some(PathBuf::from(program_data).join("Epic/UnrealEngineLauncher/LauncherInstalled.dat"))
    } else if cfg!(target_os = "macos") {
        dirs::home_dir().map(|home| {
            home.join("Library/Application Support/Epic/UnrealEngineLauncher/LauncherInstalled.dat")
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_engine(root: &Path, installed: bool) {
        fs::create_dir_all(root.join("Engine/Build")).unwrap();
        fs::write(
            root.join("Engine/Build/Build.version"),
            r#"{"MajorVersion": 5, "MinorVersion": 4, "PatchVersion": 2, "BranchName": "++UE5+Release-5.4"}"#,
        )
        .unwrap();
        if installed {
            fs::write(root.join("Engine/Build/InstalledBuild.txt"), "").unwrap();
        }
    }

    #[test]
    fn reads_engine_version() {
        let dir = tempfile::tempdir().unwrap();
        fake_engine(dir.path(), true);
        let engine = Engine::at(dir.path()).unwrap();
        assert_eq!(engine.version(), "5.4");
        assert!(!engine.is_source_build);
        assert_eq!(
            engine.editor_configurations(),
            &["Development", "DebugGame"]
        );
        assert!(
            engine
                .editor_executable(Platform::Win64, "Development")
                .ends_with("Engine/Binaries/Win64/UnrealEditor.exe")
        );
        assert!(
            engine
                .editor_executable(Platform::Win64, "Debug")
                .ends_with("Engine/Binaries/Win64/UnrealEditor-Win64-Debug.exe")
        );
        assert!(
            engine
                .editor_executable(Platform::Win64, "DebugGame")
                .ends_with("Engine/Binaries/Win64/UnrealEditor-Win64-DebugGame.exe")
        );
    }

    #[test]
    fn resolves_in_tree_and_relative_projects() {
        let dir = tempfile::tempdir().unwrap();
        fake_engine(dir.path(), false);
        let project_dir = dir.path().join("Samples/Lyra");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join("Lyra.uproject"),
            r#"{"EngineAssociation": ""}"#,
        )
        .unwrap();
        let project = Project::locate(&project_dir).unwrap();
        let engine = resolve(&project, None).unwrap();
        assert!(engine.is_source_build);
        assert_eq!(
            dunce_canonicalize(&engine.root),
            dunce_canonicalize(dir.path())
        );

        fs::write(
            project_dir.join("Lyra.uproject"),
            r#"{"EngineAssociation": "../.."}"#,
        )
        .unwrap();
        let project = Project::locate(&project_dir).unwrap();
        assert!(resolve(&project, None).is_ok());
    }

    #[test]
    fn parses_install_ini() {
        let parsed = parse_install_ini(
            "[Installations]\n{0A1B}=/home/me/UnrealEngine\nMyBuild = /opt/ue\n[Other]\nx=y\n",
        );
        assert_eq!(
            parsed,
            vec![
                ("{0A1B}".to_string(), PathBuf::from("/home/me/UnrealEngine")),
                ("MyBuild".to_string(), PathBuf::from("/opt/ue")),
            ]
        );
    }
}
