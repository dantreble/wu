#![allow(clippy::disallowed_methods, reason = "tooling is exempt")]

//! Installing the Unreal Editor plugin, registering the Explorer verb, and
//! launching Wu.

use crate::engine::Platform;
use crate::project::Project;
use anyhow::{Context as _, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const PLUGIN_NAME: &str = "WuSourceCodeAccess";

const PLUGIN_FILES: &[(&str, &str)] = &[
    (
        "WuSourceCodeAccess.uplugin",
        include_str!("../unreal-plugin/WuSourceCodeAccess/WuSourceCodeAccess.uplugin"),
    ),
    (
        "Source/WuSourceCodeAccess/WuSourceCodeAccess.Build.cs",
        include_str!(
            "../unreal-plugin/WuSourceCodeAccess/Source/WuSourceCodeAccess/WuSourceCodeAccess.Build.cs"
        ),
    ),
    (
        "Source/WuSourceCodeAccess/Private/WuBlueprintOpener.cpp",
        include_str!(
            "../unreal-plugin/WuSourceCodeAccess/Source/WuSourceCodeAccess/Private/WuBlueprintOpener.cpp"
        ),
    ),
    (
        "Source/WuSourceCodeAccess/Private/WuBlueprintOpener.h",
        include_str!(
            "../unreal-plugin/WuSourceCodeAccess/Source/WuSourceCodeAccess/Private/WuBlueprintOpener.h"
        ),
    ),
    (
        "Source/WuSourceCodeAccess/Private/WuSourceCodeAccessModule.cpp",
        include_str!(
            "../unreal-plugin/WuSourceCodeAccess/Source/WuSourceCodeAccess/Private/WuSourceCodeAccessModule.cpp"
        ),
    ),
    (
        "Source/WuSourceCodeAccess/Private/WuSourceCodeAccessor.cpp",
        include_str!(
            "../unreal-plugin/WuSourceCodeAccess/Source/WuSourceCodeAccess/Private/WuSourceCodeAccessor.cpp"
        ),
    ),
    (
        "Source/WuSourceCodeAccess/Private/WuSourceCodeAccessor.h",
        include_str!(
            "../unreal-plugin/WuSourceCodeAccess/Source/WuSourceCodeAccess/Private/WuSourceCodeAccessor.h"
        ),
    ),
];

/// Copies the plugin into `<Project>/Plugins/Developer/WuSourceCodeAccess`.
/// With `make_default`, also selects Wu as this user's source code editor.
pub fn install_plugin(
    project: &Project,
    platform: Platform,
    make_default: bool,
) -> Result<PathBuf> {
    let destination = project.dir.join("Plugins/Developer").join(PLUGIN_NAME);
    for (relative, contents) in PLUGIN_FILES {
        let path = destination.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, contents).with_context(|| format!("writing {}", path.display()))?;
    }
    if make_default {
        let ini = project
            .dir
            .join("Saved/Config")
            .join(platform.editor_config_dir())
            .join("EditorPerProjectUserSettings.ini");
        set_ini_value(
            &ini,
            "/Script/SourceCodeAccess.SourceCodeAccessSettings",
            "PreferredAccessor",
            "Wu",
        )?;
    }
    Ok(destination)
}

/// Whether the project has this version of the plugin's source.
pub fn is_plugin_current(project: &Project) -> bool {
    let plugin = project.dir.join("Plugins/Developer").join(PLUGIN_NAME);
    PLUGIN_FILES.iter().all(|(relative, contents)| {
        fs::read_to_string(plugin.join(relative)).is_ok_and(|installed| {
            // Version control may have changed the line endings.
            installed.lines().eq(contents.lines())
        })
    })
}

/// Sets `key=value` in `[section]`, creating the file or section as needed.
pub fn set_ini_value(path: &Path, section: &str, key: &str, value: &str) -> Result<()> {
    let contents = fs::read_to_string(path).unwrap_or_default();
    let header = format!("[{section}]");
    let mut lines: Vec<String> = contents.lines().map(str::to_string).collect();

    let section_start = lines.iter().position(|line| line.trim() == header);
    match section_start {
        Some(start) => {
            let end = lines[start + 1..]
                .iter()
                .position(|line| line.trim_start().starts_with('['))
                .map_or(lines.len(), |offset| start + 1 + offset);
            let existing = lines[start + 1..end].iter().position(|line| {
                line.split_once('=')
                    .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case(key))
            });
            match existing {
                Some(offset) => lines[start + 1 + offset] = format!("{key}={value}"),
                None => lines.insert(end, format!("{key}={value}")),
            }
        }
        None => {
            if lines.last().is_some_and(|line| !line.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push(header);
            lines.push(format!("{key}={value}"));
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut text = lines.join("\r\n");
    text.push_str("\r\n");
    fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

/// Finds Wu's command-line launcher.
pub fn find_wu_cli() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("WU_CLI") {
        return Ok(PathBuf::from(path));
    }
    // The packaged build must not open another Wu that is also installed.
    if let Some(path) = std::env::current_exe()
        .ok()
        .map(|helper| helper.with_file_name(if cfg!(windows) { "wu.exe" } else { "wu" }))
        .filter(|path| path.exists())
    {
        return Ok(path);
    }
    if let Ok(path) = which::which("wu") {
        return Ok(path);
    }
    let mut candidates = Vec::new();
    if cfg!(windows) {
        if let Some(local) = dirs::data_local_dir() {
            candidates.push(local.join("Programs/Wu/bin/wu.exe"));
        }
        if let Some(program_files) = std::env::var_os("ProgramFiles") {
            candidates.push(PathBuf::from(program_files).join("Wu/bin/wu.exe"));
        }
    } else if cfg!(target_os = "macos") {
        candidates.push(PathBuf::from("/Applications/Wu.app/Contents/MacOS/cli"));
    } else if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local/bin/wu"));
    }
    candidates
        .into_iter()
        .find(|path| path.exists())
        .context("could not find Wu's `wu` command; install Wu with \"Add to PATH\" or set WU_CLI")
}

/// Opens the folders in one Wu window.
pub fn launch_wu(folders: &[&Path]) -> Result<()> {
    let cli = find_wu_cli()?;
    let status = Command::new(&cli)
        .args(folders)
        .status()
        .with_context(|| format!("running {}", cli.display()))?;
    if !status.success() {
        bail!("{} exited with {status}", cli.display());
    }
    Ok(())
}

/// Adds "Open with Wu" to the Explorer context menu of `.uproject` files.
#[cfg(windows)]
pub fn register_shell_verb() -> Result<()> {
    use windows_registry::CURRENT_USER;
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy();
    // Unreal's UnrealVersionSelector registers this ProgID for .uproject.
    let verb = CURRENT_USER.create(r"Software\Classes\Unreal.ProjectFile\shell\OpenWithWu")?;
    verb.set_string("", "Open with Wu")?;
    if let Ok(wu) = find_wu_cli() {
        // bin\wu.exe -> Wu.exe carries the icon.
        let icon = wu
            .parent()
            .and_then(Path::parent)
            .map(|dir| dir.join("Wu.exe"))
            .filter(|path| path.exists())
            .unwrap_or(wu);
        verb.set_string("Icon", icon.to_string_lossy())?;
    }
    let command =
        CURRENT_USER.create(r"Software\Classes\Unreal.ProjectFile\shell\OpenWithWu\command")?;
    command.set_string("", format!("\"{exe}\" open \"%1\""))?;
    Ok(())
}

#[cfg(windows)]
pub fn unregister_shell_verb() -> Result<()> {
    windows_registry::CURRENT_USER
        .remove_tree(r"Software\Classes\Unreal.ProjectFile\shell\OpenWithWu")
        .context("removing the Open with Wu verb")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_ini_sections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Editor.ini");
        fs::write(&path, "[Other]\nA=1\n[/Script/SourceCodeAccess.SourceCodeAccessSettings]\nPreferredAccessor=VisualStudioSourceCodeAccessor\n[Last]\nB=2\n").unwrap();
        set_ini_value(
            &path,
            "/Script/SourceCodeAccess.SourceCodeAccessSettings",
            "PreferredAccessor",
            "Wu",
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("PreferredAccessor=Wu"));
        assert!(!text.contains("VisualStudio"));
        assert!(text.contains("[Last]\r\nB=2"));

        let fresh = dir.path().join("New/Editor.ini");
        set_ini_value(&fresh, "S", "K", "V").unwrap();
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "[S]\r\nK=V\r\n");
    }

    #[test]
    fn installs_plugin_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Game.uproject"), "{}").unwrap();
        let project = Project::locate(dir.path()).unwrap();
        let installed = install_plugin(&project, Platform::Win64, true).unwrap();
        assert!(installed.join("WuSourceCodeAccess.uplugin").exists());
        assert!(
            dir.path()
                .join("Saved/Config/WindowsEditor/EditorPerProjectUserSettings.ini")
                .exists()
        );
    }
}
