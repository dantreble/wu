//! Redirects from a renamed `UPROPERTY`'s old name to its new one. Without one,
//! Unreal drops the values that assets saved under the old name, and Blueprint
//! nodes that use the property break.

use crate::cpp_symbols;
use serde::{Deserialize, Serialize};
use std::ops::Range;
use std::path::{Path, PathBuf};

/// Asks for the redirect that a rename needs.
pub const FIND_COMMAND: &str = "unreal.findPropertyRedirect";
/// Adds a redirect to the text of a config file.
pub const ADD_COMMAND: &str = "unreal.addPropertyRedirect";

const SECTION: &str = "[CoreRedirects]";
const KEY: &str = "PropertyRedirects";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Renamed {
    old_name: String,
    new_name: String,
    /// The headers that the rename changed.
    files: Vec<RenamedFile>,
}

#[derive(Deserialize)]
struct RenamedFile {
    path: PathBuf,
    /// After the rename, which need not be saved yet.
    text: String,
    /// Zero-based lines with an edit.
    rows: Vec<usize>,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PropertyRedirect {
    /// Such as `/Script/Game.Door`.
    class_path: String,
    old_name: String,
    new_name: String,
    /// The config file the redirect belongs in. It may not exist.
    config_path: PathBuf,
    /// The project's config, for a plugin's property. It may hold redirects from
    /// before the plugin had its own.
    project_config_path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddRedirect {
    redirect: PropertyRedirect,
    text: String,
    /// Changes earlier redirects without adding the new one, which another
    /// config gets.
    only_earlier: bool,
}

/// `None` if the renamed symbol is not a property that Unreal saves by name.
pub fn find(renamed: &Renamed) -> Option<PropertyRedirect> {
    let old_name = saved_name(&renamed.old_name);
    let new_name = saved_name(&renamed.new_name);
    // Unreal's names ignore case.
    if old_name.eq_ignore_ascii_case(new_name) {
        return None;
    }
    renamed.files.iter().find_map(|file| {
        let class = cpp_symbols::class_of_property(&file.text, &renamed.new_name, &file.rows)?;
        let place = Place::of(&file.path)?;
        Some(PropertyRedirect {
            class_path: format!("/Script/{}.{class}", place.module),
            old_name: old_name.to_string(),
            new_name: new_name.to_string(),
            config_path: place.config_path,
            project_config_path: place.project_config_path,
        })
    })
}

/// Unreal Header Tool leaves the suffix out of the property's name, so that old
/// values still load into a deprecated property.
fn saved_name(name: &str) -> &str {
    name.strip_suffix("_DEPRECATED").unwrap_or(name)
}

struct Place {
    module: String,
    config_path: PathBuf,
    project_config_path: Option<PathBuf>,
}

impl Place {
    /// `None` outside a project, such as in an engine plugin, because the redirect
    /// would not travel with the code.
    fn of(header: &Path) -> Option<Self> {
        let mut module = None;
        let mut plugin_config = None;
        for folder in header.ancestors().skip(1) {
            if module.is_none() {
                module = name_of_file(folder, ".Build.cs");
            }
            if plugin_config.is_none() {
                plugin_config = name_of_file(folder, ".uplugin")
                    .map(|plugin| folder.join("Config").join(format!("Default{plugin}.ini")));
            }
            if name_of_file(folder, ".uproject").is_some() {
                let project_config = folder.join("Config").join("DefaultEngine.ini");
                let (config_path, project_config_path) = match plugin_config {
                    Some(plugin_config) => (
                        plugin_config,
                        Some(project_config).filter(|path| path.is_file()),
                    ),
                    None => (project_config, None),
                };
                return Some(Self {
                    module: module?,
                    config_path,
                    project_config_path,
                });
            }
        }
        None
    }
}

/// The name before `suffix` of the file in `folder` that has it.
fn name_of_file(folder: &Path, suffix: &str) -> Option<String> {
    let entries = std::fs::read_dir(folder).ok()?;
    entries.flatten().find_map(|entry| {
        let name = entry.file_name();
        Some(name.to_str()?.strip_suffix(suffix)?.to_string())
    })
}

/// The text of a config file with the redirect in it. Unreal does not follow one
/// redirect to the next, so earlier ones to the old name now lead to the new one.
pub fn add(
    AddRedirect {
        redirect,
        text,
        only_earlier,
    }: &AddRedirect,
) -> String {
    let PropertyRedirect {
        class_path,
        old_name,
        new_name,
        ..
    } = redirect;
    let mut lines: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut section_end = None;
    let mut is_changed = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_section = trimmed.eq_ignore_ascii_case(SECTION);
        }
        let mut line = line.to_string();
        if in_section && let Some(existing) = Existing::parse(&line) {
            // Unreal applies redirects even where a property has the old name, so
            // one away from the new name would take that property's values. Two
            // from the same name conflict.
            if existing.is_from(class_path, new_name) || existing.is_from(class_path, old_name) {
                is_changed = true;
                continue;
            }
            if existing.is_to(class_path, old_name) {
                let range = existing.new_property;
                line.replace_range(range, new_name);
                is_changed = true;
            }
        }
        lines.push(line);
        if in_section && !trimmed.is_empty() {
            section_end = Some(lines.len());
        }
    }

    if *only_earlier {
        if !is_changed {
            return text.clone();
        }
        let mut changed = lines.join("\n");
        if text.ends_with('\n') {
            changed.push('\n');
        }
        return changed;
    }
    let added =
        format!("+{KEY}=(OldName=\"{class_path}.{old_name}\",NewName=\"{class_path}.{new_name}\")");
    match section_end {
        Some(end) => lines.insert(end, added),
        None => {
            while lines.last().is_some_and(|line| line.trim().is_empty()) {
                lines.pop();
            }
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.extend([SECTION.to_string(), added]);
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// A property redirect in a config file.
struct Existing<'a> {
    old_outer: &'a str,
    old_property: &'a str,
    new_outer: &'a str,
    /// Where the line has the new property's name.
    new_property: Range<usize>,
    line: &'a str,
}

impl<'a> Existing<'a> {
    /// `None` for anything else, and for redirects that match parts of names.
    fn parse(line: &'a str) -> Option<Self> {
        let (key, value) = line.split_once('=')?;
        if !key
            .trim()
            .trim_start_matches(['+', '.'])
            .eq_ignore_ascii_case(KEY)
            || value.contains("...")
            || value.to_ascii_lowercase().contains("matchsubstring=true")
        {
            return None;
        }
        let old = field(line, "OldName=")?;
        let new = field(line, "NewName=")?;
        let property_of = |name: &Range<usize>| {
            let start = line[name.clone()]
                .rfind(['.', ':'])
                .map_or(name.start, |separator| name.start + separator + 1);
            (line[name.start..start].trim_end_matches(['.', ':']), start)
        };
        let (old_outer, old_start) = property_of(&old);
        let (new_outer, new_start) = property_of(&new);
        Some(Self {
            old_outer,
            old_property: &line[old_start..old.end],
            // The new name may leave out what it shares with the old one.
            new_outer: if new_outer.is_empty() {
                old_outer
            } else {
                new_outer
            },
            new_property: new_start..new.end,
            line,
        })
    }

    fn is_from(&self, class_path: &str, property: &str) -> bool {
        self.old_property.eq_ignore_ascii_case(property) && is_class(self.old_outer, class_path)
    }

    fn is_to(&self, class_path: &str, property: &str) -> bool {
        self.line[self.new_property.clone()].eq_ignore_ascii_case(property)
            && is_class(self.new_outer, class_path)
    }
}

/// Whether `outer`, which may leave out the module, names the class.
fn is_class(outer: &str, class_path: &str) -> bool {
    outer.eq_ignore_ascii_case(class_path)
        || class_path
            .rsplit_once('.')
            .is_some_and(|(_, class)| outer.eq_ignore_ascii_case(class))
}

/// The value after `key`, with or without quotes.
fn field(line: &str, key: &str) -> Option<Range<usize>> {
    let key_start = line.to_ascii_lowercase().find(&key.to_ascii_lowercase())?;
    let start = key_start + key.len();
    let value = &line[start..];
    let (start, value) = match value.strip_prefix('"') {
        Some(value) => (start + 1, value),
        None => (start, value),
    };
    let length = value.find(['"', ',', ')'])?;
    Some(start..start + length)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn renamed(path: &Path, text: &str, old_name: &str, new_name: &str) -> Renamed {
        Renamed {
            old_name: old_name.into(),
            new_name: new_name.into(),
            files: vec![RenamedFile {
                path: path.into(),
                text: text.into(),
                rows: text
                    .lines()
                    .enumerate()
                    .filter(|(_, line)| line.contains(new_name))
                    .map(|(row, _)| row)
                    .collect(),
            }],
        }
    }

    fn redirect(old_name: &str, new_name: &str) -> PropertyRedirect {
        PropertyRedirect {
            class_path: "/Script/Game.Door".into(),
            old_name: old_name.into(),
            new_name: new_name.into(),
            config_path: PathBuf::new(),
            project_config_path: None,
        }
    }

    fn add_to(text: &str, old_name: &str, new_name: &str) -> String {
        add(&AddRedirect {
            redirect: redirect(old_name, new_name),
            text: text.into(),
            only_earlier: false,
        })
    }

    #[test]
    fn finds_redirects_for_properties_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("Plugins/Doors/Source/DoorsEditor")).unwrap();
        fs::create_dir_all(root.join("Source/Game")).unwrap();
        for file in [
            "Game.uproject",
            "Source/Game/Game.Build.cs",
            "Plugins/Doors/Doors.uplugin",
            "Plugins/Doors/Source/DoorsEditor/DoorsEditor.Build.cs",
        ] {
            fs::write(root.join(file), "{}").unwrap();
        }
        let header = root.join("Source/Game/Things/Door.h");
        let text = "UCLASS()\nclass GAME_API ADoor : public AActor {\nGENERATED_BODY()\n\
            UPROPERTY(EditAnywhere)\nfloat Width = 1;\n\
            UFUNCTION()\nvoid Slam();\nint32 Plain;\n};\n\
            USTRUCT()\nstruct FHinge {\nGENERATED_BODY()\nUPROPERTY() int32 Count;\n};\n";
        let find_in = |path: &Path, old: &str, new: &str| find(&renamed(path, text, old, new));

        assert_eq!(
            find_in(&header, "Size", "Width"),
            Some(PropertyRedirect {
                config_path: root.join("Config").join("DefaultEngine.ini"),
                ..redirect("Size", "Width")
            })
        );
        assert_eq!(
            find_in(&header, "Number", "Count").unwrap().class_path,
            "/Script/Game.Hinge"
        );
        let plugin = root.join("Plugins/Doors");
        let in_plugin = find_in(
            &plugin.join("Source/DoorsEditor/Public/Door.h"),
            "Size",
            "Width",
        )
        .unwrap();
        assert_eq!(in_plugin.class_path, "/Script/DoorsEditor.Door");
        assert_eq!(
            in_plugin.config_path,
            plugin.join("Config").join("DefaultDoors.ini")
        );
        assert_eq!(in_plugin.project_config_path, None, "no such file");
        let project_config = root.join("Config").join("DefaultEngine.ini");
        fs::create_dir(root.join("Config")).unwrap();
        fs::write(&project_config, "").unwrap();
        let in_plugin = find_in(
            &plugin.join("Source/DoorsEditor/Public/Door.h"),
            "Size",
            "Width",
        )
        .unwrap();
        assert_eq!(in_plugin.project_config_path, Some(project_config));

        assert_eq!(find_in(&header, "Close", "Slam"), None, "a function");
        assert_eq!(find_in(&header, "Bare", "Plain"), None, "not reflected");
        assert_eq!(find_in(&header, "width", "Width"), None, "only case");
        assert_eq!(find_in(Path::new("/Engine/Door.h"), "Size", "Width"), None);
        let mut elsewhere = renamed(&header, text, "Size", "Width");
        elsewhere.files[0].rows = vec![1];
        assert_eq!(find(&elsewhere), None, "another symbol's edit");
    }

    #[test]
    fn deprecating_keeps_the_saved_name() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Game.uproject"), "{}").unwrap();
        fs::write(dir.path().join("Game.Build.cs"), "").unwrap();
        let root = dir.path();
        let text = "UCLASS() class ADoor { GENERATED_BODY() UPROPERTY() int32 Size_DEPRECATED; };";
        let find_from = |old: &str| {
            let header = root.join("Door.h");
            find(&renamed(&header, text, old, "Size_DEPRECATED"))
        };
        assert_eq!(find_from("Size"), None);
        assert_eq!(find_from("Width").unwrap().new_name, "Size");
    }

    #[test]
    fn adds_to_the_section_or_makes_it() {
        const ADDED: &str = "+PropertyRedirects=(OldName=\"/Script/Game.Door.A\",NewName=\"/Script/Game.Door.B\")\n";
        assert_eq!(add_to("", "A", "B"), format!("[CoreRedirects]\n{ADDED}"));
        assert_eq!(
            add_to("[Other]\nX=1\n\n", "A", "B"),
            format!("[Other]\nX=1\n\n[CoreRedirects]\n{ADDED}")
        );
        assert_eq!(
            add_to(
                "[coreredirects]\n+ClassRedirects=(X)\n\n[Other]\nX=1\n",
                "A",
                "B"
            ),
            format!("[coreredirects]\n+ClassRedirects=(X)\n{ADDED}\n[Other]\nX=1\n")
        );
    }

    #[test]
    fn changes_only_earlier_redirects() {
        let change = |text: &str| {
            add(&AddRedirect {
                redirect: redirect("B", "C"),
                text: text.into(),
                only_earlier: true,
            })
        };
        assert_eq!(
            change(
                "[CoreRedirects]\n\
                +PropertyRedirects=(OldName=\"Door.A\",NewName=\"Door.B\")\n\
                +PropertyRedirects=(OldName=\"Door.C\",NewName=\"Door.D\")\n\n[Other]"
            ),
            "[CoreRedirects]\n\
            +PropertyRedirects=(OldName=\"Door.A\",NewName=\"Door.C\")\n\n[Other]"
        );
        for unrelated in ["", "[Other]\nX=1", "[CoreRedirects]\n\n\n"] {
            assert_eq!(change(unrelated), unrelated);
        }
    }

    #[test]
    fn keeps_earlier_redirects_working() {
        let once = add_to("", "A", "B");
        let twice = add_to(&once, "B", "C");
        assert_eq!(
            twice,
            "[CoreRedirects]\n\
            +PropertyRedirects=(OldName=\"/Script/Game.Door.A\",NewName=\"/Script/Game.Door.C\")\n\
            +PropertyRedirects=(OldName=\"/Script/Game.Door.B\",NewName=\"/Script/Game.Door.C\")\n"
        );
        assert_eq!(add_to(&once, "A", "B"), once, "already there");
        // Renamed back: nothing may lead away from the name in use.
        assert_eq!(
            add_to(&once, "B", "A"),
            "[CoreRedirects]\n\
            +PropertyRedirects=(OldName=\"/Script/Game.Door.B\",NewName=\"/Script/Game.Door.A\")\n"
        );

        let short = "[CoreRedirects]\n\
            +PropertyRedirects=(OldName=\"Door.Old\",NewName=\"a\")\n\
            PropertyRedirects = (OldName=Door:Older, NewName=Door.A)\n\
            +PropertyRedirects=(OldName=\"Window.Old\",NewName=\"A\")\n\
            +PropertyRedirects=(OldName=\"/Script/Other.Door.Old\",NewName=\"A\")\n\
            ;+PropertyRedirects=(OldName=\"Door.B\",NewName=\"A\")\n";
        let changed = add_to(short, "A", "B");
        assert!(changed.starts_with(
            "[CoreRedirects]\n\
            +PropertyRedirects=(OldName=\"Door.Old\",NewName=\"B\")\n\
            PropertyRedirects = (OldName=Door:Older, NewName=Door.B)\n\
            +PropertyRedirects=(OldName=\"Window.Old\",NewName=\"A\")\n\
            +PropertyRedirects=(OldName=\"/Script/Other.Door.Old\",NewName=\"A\")\n\
            ;+PropertyRedirects=(OldName=\"Door.B\",NewName=\"A\")\n"
        ));
    }
}
