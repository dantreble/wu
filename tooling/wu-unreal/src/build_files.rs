//! Keeps the files of the normal build as they were while UnrealBuildTool
//! generates the compile database. In an installed engine it writes them for a
//! build without unity files, and the next build then compiles everything.

use crate::project::Project;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What UnrealBuildTool writes as text: response files, definitions, merged
/// source files, and lists of what was built.
const EXTENSIONS: &[&str] = &["rsp", "h", "cpp", "json", "modules", "target"];

struct BuildFile {
    path: PathBuf,
    contents: Vec<u8>,
    modified: SystemTime,
}

/// Puts the files back when dropped, so that an error on the way does not leave
/// them changed.
pub struct BuildFiles {
    files: Vec<BuildFile>,
    until: Option<SystemTime>,
}

impl BuildFiles {
    pub fn read(project: &Project) -> Self {
        let mut files = Vec::new();
        for folder in generated_folders(&project.dir) {
            collect(&folder, &mut files);
        }
        Self { files, until: None }
    }

    /// Later changes are another build's, and stay.
    pub fn stop_watching(&mut self) {
        self.until = Some(SystemTime::now());
    }
}

impl Drop for BuildFiles {
    fn drop(&mut self) {
        let until = self.until.unwrap_or_else(SystemTime::now);
        for file in &self.files {
            if let Err(error) = file.restore(until) {
                eprintln!(
                    "wu-unreal: the next build may take longer, because {} changed: {error}",
                    file.path.display()
                );
            }
        }
    }
}

impl BuildFile {
    fn restore(&self, until: SystemTime) -> std::io::Result<()> {
        // A file that is gone was replaced by one with another name.
        let Ok(metadata) = fs::metadata(&self.path) else {
            return Ok(());
        };
        let modified = metadata.modified()?;
        if modified == self.modified || modified > until {
            return Ok(());
        }
        let has_changed = fs::read(&self.path)? != self.contents;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .truncate(has_changed)
            .open(&self.path)?;
        if has_changed {
            file.write_all(&self.contents)?;
        }
        file.set_modified(self.modified)
    }
}

/// `Intermediate/Build` and `Binaries` of the project and its plugins.
fn generated_folders(project_dir: &Path) -> Vec<PathBuf> {
    let mut owners = vec![project_dir.to_path_buf()];
    collect_plugins(&project_dir.join("Plugins"), &mut owners);
    owners
        .iter()
        .flat_map(|owner| [owner.join("Intermediate/Build"), owner.join("Binaries")])
        .collect()
}

fn collect_plugins(folder: &Path, plugins: &mut Vec<PathBuf>) {
    let entries: Vec<PathBuf> = subfolders(folder);
    let is_plugin = fs::read_dir(folder).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            Path::new(&entry.file_name())
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("uplugin"))
        })
    });
    if is_plugin {
        plugins.push(folder.to_path_buf());
        // Plugins do not hold others, and their content can be large.
        return;
    }
    for entry in entries {
        collect_plugins(&entry, plugins);
    }
}

fn subfolders(folder: &Path) -> Vec<PathBuf> {
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

fn collect(folder: &Path, files: &mut Vec<BuildFile>) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            // UnrealHeaderTool's output is what clangd needs to be up to date.
            if entry.file_name() != "UHT" {
                collect(&path, files);
            }
        } else if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| EXTENSIONS.contains(&extension))
            && let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified())
            && let Ok(contents) = fs::read(&path)
        {
            files.push(BuildFile {
                path,
                contents,
                modified,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn puts_back_what_generating_the_database_changed() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let write = |path: &str, contents: &str, modified: SystemTime| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
            let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(modified).unwrap();
        };
        let read = |path: &str| {
            let path = root.join(path);
            let modified = fs::metadata(&path).unwrap().modified().unwrap();
            (fs::read_to_string(&path).unwrap(), modified)
        };
        let time = |seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        let build = "Intermediate/Build/Win64/x64";
        let shared = format!("{build}/Game/Game.Shared.rsp");
        let touched = format!("{build}/Game/Module.Game.cpp");
        let rebuilt = format!("{build}/Game/Game.dll.rsp");
        let plugin = format!("Plugins/Group/Loot/{build}/Loot/Loot.Shared.rsp");
        let header = "Intermediate/Build/Win64/Inc/Game/UHT/Door.generated.h";
        fs::write(root.join("Game.uproject"), "{}").unwrap();
        write("Plugins/Group/Loot/Loot.uplugin", "{}", time(1));
        for path in [&shared, &touched, &rebuilt, &plugin, header] {
            write(path, "before", time(1));
        }

        let mut files = BuildFiles::read(&Project::locate(root).unwrap());
        for path in [&shared, &plugin, header] {
            write(path, "database", time(2));
        }
        write(&touched, "before", time(2));
        write(&rebuilt, "next build", time(9));
        files.until = Some(time(5));
        drop(files);

        for path in [&shared, &touched, &plugin] {
            assert_eq!(read(path), ("before".to_string(), time(1)), "{path}");
        }
        assert_eq!(read(header).0, "database");
        assert_eq!(read(&rebuilt).0, "next build");
    }
}
