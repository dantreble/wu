//! Which module, and which plugin, a project has to depend on before it can
//! include a header.

use crate::build_rules::{self, Dependency};
use crate::code_index::{file_key, is_under, normalize};
use crate::index_scope::TargetExport;
use crate::modules::{Module, Modules};
use anyhow::{Context as _, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Module types that a packaged game does not contain.
const EDITOR_TYPES: &[&str] = &[
    "Editor",
    "EditorNoCommandlet",
    "EditorAndProgram",
    "UncookedOnly",
];

/// A `.uproject` or `.uplugin`, as far as it matters here.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct Descriptor {
    enabled_by_default: Option<bool>,
    modules: Vec<DescribedModule>,
    plugins: Vec<PluginReference>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct DescribedModule {
    name: String,
    r#type: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct PluginReference {
    name: String,
    enabled: bool,
}

struct DescriptorFile {
    path: PathBuf,
    contents: Descriptor,
}

impl DescriptorFile {
    /// The descriptor of the plugin or project that `file` belongs to.
    fn of(file: &Path) -> Option<Self> {
        let path = file.ancestors().skip(1).find_map(|folder| {
            fs::read_dir(folder)
                .ok()?
                .flatten()
                .map(|entry| entry.path())
                .find(|path| {
                    path.extension().is_some_and(|extension| {
                        extension.eq_ignore_ascii_case("uplugin")
                            || extension.eq_ignore_ascii_case("uproject")
                    })
                })
        })?;
        let text = fs::read_to_string(&path).ok()?;
        let contents = serde_json_lenient::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        Some(Self { path, contents })
    }

    fn is_plugin(&self) -> bool {
        self.path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("uplugin"))
    }

    fn name(&self) -> String {
        let stem = self.path.file_stem().unwrap_or_default();
        stem.to_string_lossy().into_owned()
    }

    fn has_editor_module(&self, name: &str) -> bool {
        self.contents.modules.iter().any(|module| {
            module.name == name
                && EDITOR_TYPES
                    .iter()
                    .any(|kind| kind.eq_ignore_ascii_case(&module.r#type))
        })
    }
}

/// What has to change on disk for a file to be able to include a header.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// For the quick fix: `add module UMG to Game.Build.cs`.
    pub description: String,
    /// Files and their new contents.
    changes: Vec<(PathBuf, String)>,
}

impl Plan {
    pub fn apply(&self) -> Result<()> {
        for (path, contents) in &self.changes {
            fs::write(path, contents).with_context(|| format!("changing {}", path.display()))?;
        }
        Ok(())
    }
}

/// Whether a file can use a header's module.
#[derive(Debug, PartialEq, Eq)]
pub enum Access {
    Available,
    Addable(Plan),
    /// wu cannot help: `file` is not the project's, its module's `Build.cs` is
    /// unusual, or the modules would need each other.
    Unavailable,
}

/// `None` when `file` can include `header` already, or when wu cannot help.
pub fn plan(
    modules: &mut Modules,
    graph: Option<&TargetExport>,
    project_dir: &Path,
    file: &str,
    header: &str,
) -> Option<Plan> {
    match access(modules, graph, project_dir, file, header) {
        Access::Addable(plan) => Some(plan),
        Access::Available | Access::Unavailable => None,
    }
}

/// Neither `file` nor its folder has to exist yet.
pub fn access(
    modules: &mut Modules,
    graph: Option<&TargetExport>,
    project_dir: &Path,
    file: &str,
    header: &str,
) -> Access {
    let (Some(own), Some(needed)) = (modules.containing(file), modules.containing(header)) else {
        return Access::Unavailable;
    };
    if own == needed {
        return Access::Available;
    }
    if !is_under(&normalize(&own.build_rules), &normalize(project_dir)) {
        return Access::Unavailable;
    }
    let Ok(rules) = fs::read_to_string(&own.build_rules) else {
        return Access::Unavailable;
    };
    let listed = build_rules::dependencies(&rules);
    if can_use(graph, &own.name, listed, &needed.name) {
        return Access::Available;
    }
    if depends_on(graph, &needed.name, &own.name) {
        return Access::Unavailable;
    }

    let own_descriptor = DescriptorFile::of(Path::new(file));
    let needed_descriptor = DescriptorFile::of(&needed.build_rules);
    let is_editor_only = |module: &Module, descriptor: &Option<DescriptorFile>| {
        normalize(&module.build_rules).contains("/Engine/Source/Editor/")
            || descriptor
                .as_ref()
                .is_some_and(|descriptor| descriptor.has_editor_module(&module.name))
    };
    let dependency =
        if is_editor_only(&needed, &needed_descriptor) && !is_editor_only(&own, &own_descriptor) {
            Dependency::EditorOnly
        } else if is_seen_by_others(&own, file) {
            Dependency::Public
        } else {
            Dependency::Private
        };
    let Some(rules) = build_rules::add_dependency(&rules, &own.name, &needed.name, dependency)
    else {
        return Access::Unavailable;
    };
    let mut description = format!(
        "add module {} to {}",
        needed.name,
        file_name(&own.build_rules)
    );
    let mut changes = vec![(own.build_rules, rules)];

    if let Some(own) = own_descriptor
        && let Some(plugin) = needed_descriptor.filter(DescriptorFile::is_plugin)
        && plugin.path != own.path
        && !has_plugin(&own, &plugin, graph, &needed.name, project_dir)
        && let Ok(text) = fs::read_to_string(&own.path)
        && let Some(text) = build_rules::enable_plugin(&text, &plugin.name())
    {
        description.push_str(&format!(
            " and plugin {} to {}",
            plugin.name(),
            file_name(&own.path)
        ));
        changes.push((own.path, text));
    }
    Access::Addable(Plan {
        description,
        changes,
    })
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Whether other modules can include `file`, and so need what it includes.
fn is_seen_by_others(module: &Module, file: &str) -> bool {
    let is_header = file
        .rsplit_once('.')
        .is_some_and(|(_, extension)| extension.to_ascii_lowercase().starts_with('h'));
    let folder = module
        .build_rules
        .parent()
        .map(|folder| normalize(&folder.join("Private")))
        .unwrap_or_default();
    is_header && !is_under(file, &folder)
}

/// Whether `own` sees `needed`'s headers: through its own dependencies, or the
/// public ones of those.
fn can_use(graph: Option<&TargetExport>, own: &str, listed: Vec<String>, needed: &str) -> bool {
    let mut queue = listed;
    let exported = graph.map(TargetExport::modules);
    if let Some(module) = exported.and_then(|modules| modules.get(own)) {
        queue.extend(module.public_dependency_modules.iter().cloned());
        queue.extend(module.private_dependency_modules.iter().cloned());
    }
    let mut seen = HashSet::new();
    while let Some(name) = queue.pop() {
        if name.eq_ignore_ascii_case(needed) {
            return true;
        }
        if let Some(module) = exported.and_then(|modules| modules.get(&name))
            && seen.insert(name)
        {
            queue.extend(module.public_dependency_modules.iter().cloned());
        }
    }
    false
}

/// Whether `module` needs `other`, in any way: a dependency back would be a cycle.
fn depends_on(graph: Option<&TargetExport>, module: &str, other: &str) -> bool {
    let Some(modules) = graph.map(TargetExport::modules) else {
        return false;
    };
    let mut queue = vec![module];
    let mut seen = HashSet::new();
    while let Some(name) = queue.pop() {
        if name == other {
            return true;
        }
        if seen.insert(name)
            && let Some(module) = modules.get(name)
        {
            queue.extend(
                module
                    .public_dependency_modules
                    .iter()
                    .chain(&module.private_dependency_modules)
                    .map(String::as_str),
            );
        }
    }
    false
}

fn has_plugin(
    own: &DescriptorFile,
    plugin: &DescriptorFile,
    graph: Option<&TargetExport>,
    module: &str,
    project_dir: &Path,
) -> bool {
    let name = plugin.name();
    let reference = own
        .contents
        .plugins
        .iter()
        .find(|reference| reference.name.eq_ignore_ascii_case(&name));
    if let Some(reference) = reference {
        return reference.enabled;
    }
    // A plugin has to list every plugin it uses, or UnrealBuildTool warns.
    if own.is_plugin() {
        return false;
    }
    // The project's own plugins are on unless they say otherwise.
    let is_default = is_under(
        &file_key(&normalize(&plugin.path)),
        &file_key(&normalize(project_dir)),
    );
    plugin.contents.enabled_by_default.unwrap_or(is_default)
        // Another plugin brings it in.
        || graph.is_some_and(|graph| graph.modules().contains_key(module))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixture {
        directory: tempfile::TempDir,
        graph: TargetExport,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let rules = |name: &str, body: &str| {
                format!(
                    "public class {name} : ModuleRules\n{{\n\tpublic {name}(ReadOnlyTargetRules Target) : base(Target)\n\t{{\n{body}\t}}\n}}\n"
                )
            };
            let lists = "\t\tPublicDependencyModuleNames.AddRange(new string[] { \"Core\", \"Engine\" });\n\t\tPrivateDependencyModuleNames.AddRange(new string[] { \"Json\" });\n";
            for (path, contents) in [
                (
                    "Game/Game.uproject",
                    "{\n\t\"Modules\": [\n\t\t{ \"Name\": \"Game\", \"Type\": \"Runtime\" },\n\t\t{ \"Name\": \"GameEditor\", \"Type\": \"Editor\" }\n\t]\n}\n".to_string(),
                ),
                ("Game/Source/Game/Game.Build.cs", rules("Game", lists)),
                (
                    "Game/Source/GameEditor/GameEditor.Build.cs",
                    rules("GameEditor", lists),
                ),
                ("Game/Plugins/Mine/Mine.uplugin", "{}".to_string()),
                (
                    "Game/Plugins/Mine/Source/Mine/Mine.Build.cs",
                    rules("Mine", lists),
                ),
                (
                    "UE/Engine/Plugins/FX/Niagara/Niagara.uplugin",
                    "{ \"EnabledByDefault\": false, \"Modules\": [{ \"Name\": \"NiagaraEditor\", \"Type\": \"Editor\" }] }".to_string(),
                ),
                (
                    "UE/Engine/Plugins/FX/Niagara/Source/Niagara/Niagara.Build.cs",
                    String::new(),
                ),
                (
                    "UE/Engine/Plugins/FX/Niagara/Source/NiagaraEditor/NiagaraEditor.Build.cs",
                    String::new(),
                ),
                ("UE/Engine/Source/Runtime/Engine/Engine.Build.cs", String::new()),
                ("UE/Engine/Source/Runtime/Slate/Slate.Build.cs", String::new()),
                ("UE/Engine/Source/Runtime/UMG/UMG.Build.cs", String::new()),
                (
                    "UE/Engine/Source/Editor/UnrealEd/UnrealEd.Build.cs",
                    String::new(),
                ),
            ] {
                let path = directory.path().join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, contents).unwrap();
            }
            let graph = serde_json::from_value(json!({ "Modules": {
                "Game": { "PublicDependencyModules": ["Core", "Engine"] },
                "GameEditor": { "PrivateDependencyModules": ["Game"] },
                "Engine": {
                    "PublicDependencyModules": ["Slate"],
                    "PrivateDependencyModules": ["Renderer"],
                },
            } }))
            .unwrap();
            Self { directory, graph }
        }

        fn path(&self, path: &str) -> String {
            normalize(&self.directory.path().join(path))
        }

        fn plan(&self, file: &str, header: &str) -> Option<Plan> {
            plan(
                &mut Modules::default(),
                Some(&self.graph),
                &self.directory.path().join("Game"),
                &self.path(file),
                &self.path(header),
            )
        }
    }

    const UMG: &str = "UE/Engine/Source/Runtime/UMG/Public/Blueprint/UserWidget.h";
    const NIAGARA: &str = "UE/Engine/Plugins/FX/Niagara/Source/Niagara/Public/NiagaraComponent.h";
    const UNREAL_ED: &str = "UE/Engine/Source/Editor/UnrealEd/Public/Editor.h";

    #[test]
    fn adds_modules_where_they_are_needed() {
        let fixture = Fixture::new();
        for (file, header, line) in [
            (
                "Game/Source/Game/Private/A.cpp",
                UMG,
                "Private…AddRange(new string[] { \"Json\", \"UMG\" });",
            ),
            (
                "Game/Source/Game/Private/A.h",
                UMG,
                "Private…AddRange(new string[] { \"Json\", \"UMG\" });",
            ),
            (
                "Game/Source/Game/Public/A.h",
                UMG,
                "Public…AddRange(new string[] { \"Core\", \"Engine\", \"UMG\" });",
            ),
            (
                "Game/Source/Game/Private/A.cpp",
                UNREAL_ED,
                "\tPrivate…Add(\"UnrealEd\");",
            ),
            (
                "Game/Source/GameEditor/Private/A.cpp",
                UNREAL_ED,
                "\t\tPrivate…AddRange(new string[] { \"Json\", \"UnrealEd\" });",
            ),
        ] {
            let plan = fixture.plan(file, header).unwrap();
            let line = line.replace('…', "DependencyModuleNames.");
            assert_eq!(plan.changes.len(), 1, "{file}");
            assert!(plan.changes[0].1.contains(&line), "{}", plan.changes[0].1);
        }
    }

    #[test]
    fn leaves_modules_that_are_there() {
        let fixture = Fixture::new();
        for (file, header) in [
            // Its own, a listed one, and one that a listed one passes on.
            (
                "Game/Source/Game/Private/A.cpp",
                "Game/Source/Game/Public/B.h",
            ),
            (
                "Game/Source/Game/Private/A.cpp",
                "UE/Engine/Source/Runtime/Engine/Classes/Actor.h",
            ),
            (
                "Game/Source/Game/Private/A.cpp",
                "UE/Engine/Source/Runtime/Slate/Public/SButton.h",
            ),
            // Would be a cycle.
            (
                "Game/Source/Game/Private/A.cpp",
                "Game/Source/GameEditor/Public/B.h",
            ),
            // The engine is not the project's to change.
            ("UE/Engine/Source/Runtime/Engine/Private/A.cpp", UMG),
        ] {
            assert_eq!(fixture.plan(file, header), None, "{file} {header}");
        }
    }

    #[test]
    fn enables_the_plugin() {
        let fixture = Fixture::new();
        let plan = fixture
            .plan("Game/Source/Game/Private/A.cpp", NIAGARA)
            .unwrap();
        assert_eq!(
            plan.description,
            "add module Niagara to Game.Build.cs and plugin Niagara to Game.uproject"
        );
        plan.apply().unwrap();
        assert_eq!(
            fixture.plan("Game/Source/Game/Private/A.cpp", NIAGARA),
            None
        );
        // Enabled now, so only the other module is missing.
        let editor = fixture
            .plan(
                "Game/Source/GameEditor/Private/A.cpp",
                "UE/Engine/Plugins/FX/Niagara/Source/NiagaraEditor/Public/E.h",
            )
            .unwrap();
        assert_eq!(
            editor.description,
            "add module NiagaraEditor to GameEditor.Build.cs"
        );
        // A plugin lists what it uses itself.
        let mine = fixture
            .plan("Game/Plugins/Mine/Source/Mine/Private/A.cpp", NIAGARA)
            .unwrap();
        assert!(mine.description.ends_with("plugin Niagara to Mine.uplugin"));
        // The project's own plugins are on already.
        let project = fixture
            .plan(
                "Game/Source/Game/Private/A.cpp",
                "Game/Plugins/Mine/Source/Mine/Public/M.h",
            )
            .unwrap();
        assert_eq!(project.description, "add module Mine to Game.Build.cs");
    }
}
