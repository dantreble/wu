//! Which Unreal module a file belongs to, and how other code includes its
//! headers. Both follow from UnrealBuildTool's folder rules.

use crate::code_index::normalize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const BUILD_RULES: &str = ".Build.cs";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Module {
    pub name: String,
    pub build_rules: PathBuf,
}

impl Module {
    /// `path` from the module's folder, with forward slashes.
    fn relative<'a>(&self, path: &'a str) -> Option<&'a str> {
        let folder = normalize(self.build_rules.parent()?);
        path.get(folder.len()..)?.strip_prefix('/')
    }

    /// How code in this module (`is_own`) or in another one includes `header`.
    /// `None` when that code may not: the header is private.
    pub fn include_path<'a>(&self, header: &'a str, is_own: bool) -> Option<&'a str> {
        let relative = self.relative(header)?;
        let Some((folder, rest)) = relative.split_once('/') else {
            return is_own.then_some(relative);
        };
        match folder.to_ascii_lowercase().as_str() {
            "public" | "classes" => Some(rest),
            "private" | "internal" => is_own.then_some(rest),
            _ => is_own.then_some(relative),
        }
    }
}

/// Finds modules by looking for `*.Build.cs` in the folders above a file, and
/// remembers what it saw.
#[derive(Default)]
pub struct Modules {
    of_folder: HashMap<PathBuf, Option<Module>>,
}

impl Modules {
    pub fn containing(&mut self, file: &str) -> Option<Module> {
        let mut passed = Vec::new();
        let mut found = None;
        for folder in Path::new(file).ancestors().skip(1) {
            if let Some(known) = self.of_folder.get(folder) {
                found = known.clone();
                break;
            }
            passed.push(folder.to_path_buf());
            found = module_in(folder);
            if found.is_some() {
                break;
            }
        }
        for folder in passed {
            self.of_folder.insert(folder, found.clone());
        }
        found
    }
}

fn module_in(folder: &Path) -> Option<Module> {
    let mut modules: Vec<Module> = std::fs::read_dir(folder)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let stem_length = name.len().checked_sub(BUILD_RULES.len())?;
            let is_rules = name
                .get(stem_length..)
                .is_some_and(|end| end.eq_ignore_ascii_case(BUILD_RULES));
            is_rules.then(|| Module {
                name: name[..stem_length].to_string(),
                build_rules: entry.path(),
            })
        })
        .collect();
    // A folder can hold variants of its module, such as one per platform.
    let folder_name = folder.file_name()?.to_string_lossy();
    modules.sort_by_key(|module| {
        (
            !module.name.eq_ignore_ascii_case(&folder_name),
            module.name.clone(),
        )
    });
    modules.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn finds_modules_and_include_paths() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir_all(root.join("Game/Private/AI")).unwrap();
        fs::create_dir_all(root.join("Game/Nested/Public")).unwrap();
        for rules in [
            "Game/Alternative.Build.cs",
            "Game/Game.Build.cs",
            "Game/Nested/Nested.Build.cs",
        ] {
            fs::write(root.join(rules), "").unwrap();
        }
        let path = |relative: &str| normalize(&root.join(relative));
        let mut modules = Modules::default();
        let game = modules.containing(&path("Game/Private/AI/Bot.h")).unwrap();
        assert_eq!(game.name, "Game");
        for (header, own, other) in [
            ("Game/Private/AI/Bot.h", Some("AI/Bot.h"), None),
            ("Game/Public/UI/Hud.h", Some("UI/Hud.h"), Some("UI/Hud.h")),
            ("Game/Classes/Old.h", Some("Old.h"), Some("Old.h")),
            ("Game/Weapons/Gun.h", Some("Weapons/Gun.h"), None),
            ("Game/Game.h", Some("Game.h"), None),
        ] {
            let header = path(header);
            assert_eq!(game.include_path(&header, true), own);
            assert_eq!(game.include_path(&header, false), other);
        }
        let nested = modules.containing(&path("Game/Nested/Public/A.h")).unwrap();
        assert_eq!(nested.name, "Nested");
        assert_eq!(modules.containing(&path("Loose.h")), None);
    }
}
