//! `wu-unreal new-class`: the work behind Wu's "New Unreal Class" dialog.
//!
//! The dialog starts one process and talks to it in lines of JSON until it
//! closes. The code index and its list of classes stay in this process, so they
//! cost Wu no memory once the dialog is gone.
//!
//! The files come from the templates the engine ships, the ones Unreal's own
//! "New C++ Class" wizard fills in, and go where that wizard would put them.

use crate::code_index::scanner::{EXPORTED, FINAL, UNREAL_CLASS};
use crate::code_index::{Found, Index, file_key, normalize};
use crate::engine::{self, Engine};
use crate::index_command;
use crate::index_scope::TargetExport;
use crate::missing_modules::{self, Access};
use crate::modules::Modules;
use crate::project::Project;
use crate::setup::{DATABASE_DIR, MODULES_FILE};
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};

#[derive(clap::Args)]
pub struct NewClassArgs {
    /// A .uproject file, or a directory that contains one.
    #[arg(default_value = ".")]
    project: PathBuf,
    /// Engine root. Overrides EngineAssociation.
    #[arg(long)]
    engine: Option<PathBuf>,
    /// The folder to offer first, if it is inside a module.
    #[arg(long)]
    folder: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParentKind {
    #[default]
    Class,
    Interface,
    SlateWidget,
    Empty,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parent {
    #[serde(default)]
    pub kind: ParentKind,
    /// With its prefix, such as `AActor`.
    pub name: String,
    /// The class it derives from itself.
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub module: String,
    /// As written in an `#include`.
    #[serde(default)]
    pub include: String,
    /// The path of the file that declares it.
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub in_project: bool,
    /// Whether other modules can link to it.
    #[serde(default)]
    pub is_exported: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Module {
    pub name: String,
    /// Relative to the project, with forward slashes.
    pub folder: String,
    /// Where its headers go when no other folder is chosen.
    default_folder: String,
    #[serde(skip)]
    path: PathBuf,
}

#[derive(Debug, Deserialize)]
struct Request {
    id: u64,
    name: String,
    parent: Parent,
    folder: String,
    /// Write the files, rather than only say what they would be.
    #[serde(default)]
    create: bool,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Message<'a> {
    Project {
        modules: &'a [Module],
        folder: &'a str,
        common: &'a [Parent],
    },
    Progress {
        done: usize,
        total: usize,
    },
    Classes {
        classes: &'a [Parent],
        is_complete: bool,
    },
    ClassesFailed {
        message: String,
    },
    Plan {
        id: u64,
        #[serde(flatten)]
        plan: &'a Plan,
    },
    Created {
        id: u64,
        files: &'a [CreatedFile],
        /// Why a module the class needs was not added, though the files exist.
        problem: Option<String>,
    },
    Rejected {
        id: u64,
        message: String,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Plan {
    /// With its prefix.
    class_name: String,
    /// Relative to the project, with forward slashes.
    header: String,
    source: String,
    /// What else changes in the project.
    changes: Vec<String>,
    warnings: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct CreatedFile {
    path: PathBuf,
    /// Where to put the cursor, starting at 0.
    line: usize,
    column: usize,
}

fn send(message: &Message) -> Result<()> {
    let mut line = serde_json::to_string(message)?;
    line.push('\n');
    let mut output = std::io::stdout().lock();
    output.write_all(line.as_bytes())?;
    output.flush()?;
    Ok(())
}

pub fn run(args: NewClassArgs) -> Result<()> {
    let project = Project::locate(&args.project)?;
    // Setup may have been told the engine, when the project does not name one.
    let engine = engine::resolve(&project, args.engine.as_deref())
        .or_else(|error| engine_from_setup(&project).ok_or(error))?;
    let modules = find_modules(&project);
    let first_module = modules.first().context(
        "this project has no C++ code yet. Add its first class from the Unreal Editor \
         (Tools > New C++ Class), which also creates the module",
    )?;
    let folder = args
        .folder
        .and_then(|folder| {
            let folder = relative_folder(&project.dir, &std::path::absolute(folder).ok()?)?;
            let (module, inside) = module_of(&modules, &folder)?;
            Some(if inside.is_empty() {
                module.default_folder.clone()
            } else {
                folder
            })
        })
        .unwrap_or_else(|| first_module.default_folder.clone());
    let common = common_parents(&engine);
    send(&Message::Project {
        modules: &modules,
        folder: &folder,
        common: &common,
    })?;

    let graph = project.dir.join(DATABASE_DIR).join(MODULES_FILE);
    // Without it, as before setup, only modules that Build.cs lists are known.
    let graph = graph
        .exists()
        .then(|| TargetExport::load(&graph))
        .and_then(|graph| {
            graph
                .inspect_err(|error| eprintln!("wu-unreal: {error:#}"))
                .ok()
        });
    let taken = Mutex::new(TakenNames::default());
    std::thread::scope(|scope| {
        // Not stopped when the dialog closes: a first index of the engine takes a
        // minute or more, and finishing it makes the next dialog instant.
        scope.spawn(|| {
            if let Err(error) = list_classes(&project, &engine, &modules, &taken) {
                send(&Message::ClassesFailed {
                    message: format!("{error:#}"),
                })
                .ok();
            }
        });
        for line in std::io::stdin().lock().lines() {
            let request: Request = serde_json::from_str(&line?)?;
            answer(
                &project,
                &engine,
                &modules,
                graph.as_ref(),
                &taken,
                &request,
            )?;
        }
        Ok(())
    })
}

pub fn engine_from_setup(project: &Project) -> Option<Engine> {
    let marker = fs::read(project.dir.join(".wu/unreal.json")).ok()?;
    let marker: serde_json::Value = serde_json::from_slice(&marker).ok()?;
    Engine::at(Path::new(marker.get("engine_root")?.as_str()?)).ok()
}

fn answer(
    project: &Project,
    engine: &Engine,
    modules: &[Module],
    graph: Option<&TargetExport>,
    taken: &Mutex<TakenNames>,
    request: &Request,
) -> Result<()> {
    let id = request.id;
    let planned = {
        let taken = taken.lock().unwrap_or_else(PoisonError::into_inner);
        plan(&project.dir, engine, modules, graph, &taken, request)
    };
    let result = planned.and_then(|plan| {
        if request.create {
            let files = create(project, engine, modules, request, &plan)?;
            let problem = add_modules(&project.dir, engine, graph, request, &plan)
                .err()
                .map(|error| {
                    format!("The class was created, but its module was not added: {error:#}")
                });
            send(&Message::Created {
                id,
                files: &files,
                problem,
            })
        } else {
            send(&Message::Plan { id, plan: &plan })
        }
    });
    if let Err(error) = result {
        send(&Message::Rejected {
            id,
            message: format!("{error:#}"),
        })?;
    }
    Ok(())
}

/// The project's modules, the main one first and plugins' last.
fn find_modules(project: &Project) -> Vec<Module> {
    let mut modules: Vec<Module> = project
        .build_inputs()
        .into_iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.strip_suffix(".Build.cs")?;
            let directory = path.parent()?;
            let mut module = Module {
                name: name.to_string(),
                folder: relative_folder(&project.dir, directory)?,
                default_folder: String::new(),
                path: directory.to_path_buf(),
            };
            let (header_folder, _) = place(&module, &[]);
            module.default_folder = join(&module.folder, &header_folder);
            Some(module)
        })
        .collect();
    modules.sort_by_cached_key(|module| {
        (
            !module.folder.starts_with("Source"),
            module.name != project.name,
            module.name.to_lowercase(),
        )
    });
    modules
}

fn join(folder: &str, inside: &[String]) -> String {
    std::iter::once(folder)
        .chain(inside.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("/")
}

fn relative_folder(project_dir: &Path, folder: &Path) -> Option<String> {
    let project_dir = normalize(project_dir);
    let folder = normalize(folder);
    let start = folder.get(..project_dir.len())?;
    if file_key(start) != file_key(&project_dir) {
        return None;
    }
    let rest = &folder[project_dir.len()..];
    (rest.is_empty() || rest.starts_with('/')).then(|| rest.trim_matches('/').to_string())
}

/// The module whose folder holds `folder`, and the path inside it.
fn module_of<'a>(modules: &'a [Module], folder: &str) -> Option<(&'a Module, Vec<String>)> {
    modules
        .iter()
        .filter_map(|module| {
            let start = folder.get(..module.folder.len())?;
            let rest = &folder[module.folder.len()..];
            (file_key(start) == file_key(&module.folder)
                && (rest.is_empty() || rest.starts_with('/')))
            .then(|| {
                let inside = rest
                    .split('/')
                    .filter(|part| !part.is_empty())
                    .map(str::to_string)
                    .collect();
                (module, inside)
            })
        })
        .max_by_key(|(module, _)| module.folder.len())
}

/// A header's module and the path to include it by: `Engine` and
/// `GameFramework/Actor.h`. `None` when other modules cannot include it. The
/// module is empty when it has no folder of its own to be named after.
fn public_header(path: &str) -> Option<(&str, &str)> {
    let (_, inside) = path.rsplit_once("/Source/")?;
    let mut position = 0;
    let mut module = "";
    for part in inside.split('/') {
        position += part.len() + 1;
        match part {
            "Public" | "Classes" => return Some((module, inside.get(position..)?)),
            "Private" | "Internal" | "Programs" => return None,
            _ => module = part,
        }
    }
    None
}

/// As the includes of a module's own files are written.
fn include_in_module(inside: &[String]) -> String {
    let skipped = inside.first().is_some_and(|first| {
        ["Public", "Private", "Classes"]
            .iter()
            .any(|folder| first.eq_ignore_ascii_case(folder))
    });
    inside[usize::from(skipped)..].join("/")
}

/// Names already in use, without the prefix that Unreal ignores when it
/// compares them, and in lowercase.
#[derive(Default)]
struct TakenNames {
    classes: std::collections::HashMap<String, String>,
    headers: std::collections::HashMap<String, String>,
}

impl TakenNames {
    fn add(&mut self, index: &Index) {
        for found in index.symbols_flagged(UNREAL_CLASS) {
            let name = found.symbol.name;
            if let Some(short) = name.get(1..) {
                self.classes.insert(short.to_lowercase(), name.clone());
            }
        }
        // Unreal's build rejects two headers of the same name only among those
        // that declare Unreal types, and those of plugins may not be in use.
        for path in index.files_mentioning("GENERATED_BODY") {
            if let Some(name) = path.rsplit('/').next()
                && name.ends_with(".h")
                && !path.contains("/Plugins/")
            {
                self.headers.insert(name.to_lowercase(), path.clone());
            }
        }
    }
}

fn list_classes(
    project: &Project,
    engine: &Engine,
    modules: &[Module],
    taken: &Mutex<TakenNames>,
) -> Result<()> {
    let mut index = index_command::open(project, &engine.root)?;
    let [project_index, engine_index] = index.indexes.as_mut_slice() else {
        bail!("expected one index for the project and one for the engine");
    };

    let refreshed = project_index.start_refresh().run(false, &|_, _| {})?;
    project_index.finish_refresh(refreshed)?;
    project_index.prepare()?;
    let own_classes: Vec<Parent> = project_index
        .symbols_flagged(UNREAL_CLASS)
        .into_iter()
        .filter_map(|found| project_parent(&found, &project.dir, modules))
        .collect();
    taken
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .add(project_index);

    // Checking every engine file for changes takes seconds, and they rarely
    // change except when the engine is updated.
    let engine_changed = fs::metadata(engine.root.join("Engine/Build/Build.version"))
        .and_then(|metadata| metadata.modified())
        .ok();
    let is_current = engine_index
        .saved_at()
        .is_some_and(|saved| engine_changed.is_none_or(|changed| changed <= saved));
    if !is_current {
        send(&Message::Classes {
            classes: &sorted(own_classes.clone()),
            is_complete: false,
        })
        .ok();
        let refreshed = engine_index.start_refresh().run(true, &|done, total| {
            // Fails once the dialog has closed, which does not stop the indexing.
            send(&Message::Progress { done, total }).ok();
        })?;
        engine_index.finish_refresh(refreshed)?;
        engine_index.prepare()?;
    }

    let mut engine_modules = Modules::default();
    let mut classes = own_classes;
    classes.extend(
        engine_index
            .symbols_flagged(UNREAL_CLASS)
            .iter()
            .filter_map(|found| engine_parent(found, &mut engine_modules)),
    );
    taken
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .add(engine_index);
    send(&Message::Classes {
        classes: &sorted(classes),
        is_complete: true,
    })
    .ok();
    Ok(())
}

fn sorted(mut classes: Vec<Parent>) -> Vec<Parent> {
    classes.sort_by_cached_key(|class| {
        (
            class.name.get(1..).unwrap_or("").to_lowercase(),
            !class.in_project,
        )
    });
    classes.dedup_by(|left, right| left.name == right.name && left.include == right.include);
    classes
}

fn can_be_parent(found: &Found) -> bool {
    let name = &found.symbol.name;
    found.symbol.flags & FINAL == 0
        && found.symbol.container.is_empty()
        && found.path.ends_with(".h")
        && !name.starts_with("UDEPRECATED_")
        && !name.starts_with("ADEPRECATED_")
}

fn parent(found: &Found) -> Parent {
    Parent {
        name: found.symbol.name.clone(),
        header: found.path.to_string(),
        base: found
            .symbol
            .type_name
            .split(',')
            .next()
            .unwrap_or("")
            .to_string(),
        is_exported: found.symbol.flags & EXPORTED != 0,
        ..Parent::default()
    }
}

fn engine_parent(found: &Found, modules: &mut Modules) -> Option<Parent> {
    if !can_be_parent(found) || found.symbol.flags & EXPORTED == 0 {
        return None;
    }
    let (module, include) = public_header(&found.path)?;
    let module = if module.is_empty() {
        // Some plugins have their one module directly in `Source`.
        modules
            .containing(&found.path)
            .map_or_else(String::new, |module| module.name)
    } else {
        module.to_string()
    };
    Some(Parent {
        module,
        include: include.to_string(),
        ..parent(found)
    })
}

fn project_parent(found: &Found, project_dir: &Path, modules: &[Module]) -> Option<Parent> {
    if !can_be_parent(found) {
        return None;
    }
    let path = relative_folder(project_dir, Path::new(&*found.path))?;
    let (module, inside) = module_of(modules, &path)?;
    Some(Parent {
        module: module.name.clone(),
        include: include_in_module(&inside),
        in_project: true,
        ..parent(found)
    })
}

/// The classes Unreal's wizard offers first, then others that games often start
/// from.
fn common_parents(engine: &Engine) -> Vec<Parent> {
    const CLASSES: &[(&str, &str, &str, &str)] = &[
        (
            "ACharacter",
            "APawn",
            "Runtime/Engine/Classes/GameFramework/Character.h",
            "A pawn that can walk around",
        ),
        (
            "APawn",
            "AActor",
            "Runtime/Engine/Classes/GameFramework/Pawn.h",
            "An actor that a player or AI can control",
        ),
        (
            "AActor",
            "UObject",
            "Runtime/Engine/Classes/GameFramework/Actor.h",
            "An object that can be placed or spawned in the world",
        ),
        (
            "UActorComponent",
            "UObject",
            "Runtime/Engine/Classes/Components/ActorComponent.h",
            "Reusable behaviour for any actor",
        ),
        (
            "USceneComponent",
            "UActorComponent",
            "Runtime/Engine/Classes/Components/SceneComponent.h",
            "A component with a position, which others can attach to",
        ),
        (
            "UObject",
            "",
            "Runtime/CoreUObject/Public/UObject/Object.h",
            "The base of every Unreal class",
        ),
        (
            "UUserWidget",
            "UWidget",
            "Runtime/UMG/Public/Blueprint/UserWidget.h",
            "A UMG widget",
        ),
        (
            "APlayerController",
            "AController",
            "Runtime/Engine/Classes/GameFramework/PlayerController.h",
            "Turns a player's input into control of a pawn",
        ),
        (
            "AAIController",
            "AController",
            "Runtime/AIModule/Classes/AIController.h",
            "Controls a pawn with AI",
        ),
        (
            "APlayerCameraManager",
            "AActor",
            "Runtime/Engine/Classes/Camera/PlayerCameraManager.h",
            "Manages a player's camera",
        ),
        (
            "AGameModeBase",
            "AInfo",
            "Runtime/Engine/Classes/GameFramework/GameModeBase.h",
            "The rules of the game",
        ),
        (
            "AGameStateBase",
            "AInfo",
            "Runtime/Engine/Classes/GameFramework/GameStateBase.h",
            "The game's state, shared with every player",
        ),
        (
            "APlayerState",
            "AInfo",
            "Runtime/Engine/Classes/GameFramework/PlayerState.h",
            "One player's state, shared with every player",
        ),
        (
            "AHUD",
            "AActor",
            "Runtime/Engine/Classes/GameFramework/HUD.h",
            "A player's heads-up display",
        ),
        (
            "AWorldSettings",
            "AInfo",
            "Runtime/Engine/Classes/GameFramework/WorldSettings.h",
            "A level's settings",
        ),
        (
            "UGameInstance",
            "UObject",
            "Runtime/Engine/Classes/Engine/GameInstance.h",
            "Lives as long as the running game",
        ),
        (
            "UGameInstanceSubsystem",
            "USubsystem",
            "Runtime/Engine/Public/Subsystems/GameInstanceSubsystem.h",
            "Created with each game instance",
        ),
        (
            "UWorldSubsystem",
            "USubsystem",
            "Runtime/Engine/Public/Subsystems/WorldSubsystem.h",
            "Created with each world",
        ),
        (
            "UPrimaryDataAsset",
            "UDataAsset",
            "Runtime/Engine/Classes/Engine/DataAsset.h",
            "Data edited as an asset and loaded by the Asset Manager",
        ),
        (
            "UBlueprintFunctionLibrary",
            "UObject",
            "Runtime/Engine/Classes/Kismet/BlueprintFunctionLibrary.h",
            "Static functions for Blueprints",
        ),
    ];
    let source = engine.root.join("Engine/Source");
    let mut parents: Vec<Parent> = CLASSES
        .iter()
        .filter(|(_, _, header, _)| source.join(header).is_file())
        .filter_map(|(name, base, header, description)| {
            let path = format!("/Source/{header}");
            let (module, include) = public_header(&path)?;
            Some(Parent {
                name: name.to_string(),
                base: base.to_string(),
                module: module.to_string(),
                include: include.to_string(),
                header: normalize(&source.join(header)),
                description: description.to_string(),
                is_exported: true,
                ..Parent::default()
            })
        })
        .collect();
    let special = |kind, name: &str, description: &str| Parent {
        kind,
        name: name.to_string(),
        description: description.to_string(),
        is_exported: true,
        ..Parent::default()
    };
    parents.push(special(
        ParentKind::Interface,
        "Unreal Interface",
        "Functions that unrelated classes can implement",
    ));
    parents.push(special(
        ParentKind::SlateWidget,
        "Slate Widget",
        "A widget written in C++, from SCompoundWidget",
    ));
    parents.push(special(
        ParentKind::Empty,
        "None",
        "A plain C++ class, unknown to Unreal's reflection",
    ));
    parents
}

impl Parent {
    fn prefix(&self) -> &str {
        match self.kind {
            ParentKind::Class => self.name.get(..1).unwrap_or(""),
            ParentKind::Interface => "U",
            ParentKind::SlateWidget => "S",
            ParentKind::Empty => "",
        }
    }

    /// Unreal leaves the prefix out of file names, except for Slate widgets.
    fn file_stem(&self, name: &str) -> String {
        match self.kind {
            ParentKind::SlateWidget => format!("S{name}"),
            _ => name.to_string(),
        }
    }

    fn template(&self) -> &'static str {
        match self.kind {
            ParentKind::Interface => "InterfaceClass",
            ParentKind::SlateWidget => "SlateWidget",
            ParentKind::Empty => "EmptyClass",
            ParentKind::Class => match self.name.as_str() {
                "AActor" => "ActorClass",
                "APawn" => "PawnClass",
                "ACharacter" => "CharacterClass",
                "UActorComponent" | "USceneComponent" => "ActorComponentClass",
                _ => "UObjectClass",
            },
        }
    }

    fn cpp_name(&self) -> &str {
        match self.kind {
            ParentKind::Class => &self.name,
            ParentKind::Interface => "UInterface",
            ParentKind::SlateWidget => "SCompoundWidget",
            ParentKind::Empty => "",
        }
    }

    fn include(&self) -> &str {
        match self.kind {
            ParentKind::Class => &self.include,
            ParentKind::SlateWidget => "Widgets/SCompoundWidget.h",
            // The interface template includes its own.
            ParentKind::Interface | ParentKind::Empty => "",
        }
    }

    /// The modules it needs, each with one of its headers.
    fn modules(&self, engine: &Engine) -> Vec<(&str, String)> {
        let runtime = |module: &'static str, header: &str| {
            let folder = engine.root.join("Engine/Source/Runtime").join(module);
            (module, normalize(&folder.join("Public").join(header)))
        };
        match self.kind {
            ParentKind::Class => vec![(self.module.as_str(), self.header.clone())],
            ParentKind::Interface => vec![runtime("CoreUObject", "UObject/Interface.h")],
            ParentKind::SlateWidget => vec![
                runtime("SlateCore", "Widgets/SCompoundWidget.h"),
                runtime("Slate", "SlateBasics.h"),
            ],
            ParentKind::Empty => Vec::new(),
        }
    }

    /// Whether the class in `header`, relative to the project, can use them.
    fn access(
        &self,
        project_dir: &Path,
        engine: &Engine,
        graph: Option<&TargetExport>,
        header: &str,
    ) -> Vec<(&str, Access)> {
        let header = normalize(&project_dir.join(header));
        // Read again each time, because `Build.cs` can change in between.
        let mut modules = Modules::default();
        self.modules(engine)
            .into_iter()
            .map(|(name, needed)| {
                let access =
                    missing_modules::access(&mut modules, graph, project_dir, &header, &needed);
                (name, access)
            })
            .collect()
    }
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("Enter a class name");
    }
    if !name.starts_with(|character: char| character.is_ascii_alphabetic()) {
        bail!("A class name must start with a letter");
    }
    if let Some(character) = name
        .chars()
        .find(|character| !character.is_ascii_alphanumeric() && *character != '_')
    {
        bail!("A class name can't contain {character:?}");
    }
    Ok(())
}

/// Where the files go, relative to the project.
///
/// Headers go in the chosen folder, and sources in the matching folder under
/// `Private` when that is `Public` or `Classes`. A module's own folder stands
/// for `Public` if the module is divided that way.
fn place(module: &Module, inside: &[String]) -> (Vec<String>, Vec<String>) {
    let is_split = ["Public", "Private"]
        .iter()
        .any(|folder| module.path.join(folder).is_dir());
    let Some(first) = inside.first() else {
        return if is_split {
            (vec!["Public".into()], vec!["Private".into()])
        } else {
            (Vec::new(), Vec::new())
        };
    };
    let mut source = inside.to_vec();
    if first.eq_ignore_ascii_case("Public") || first.eq_ignore_ascii_case("Classes") {
        source[0] = "Private".into();
    }
    (inside.to_vec(), source)
}

fn find_module<'a>(modules: &'a [Module], folder: &str) -> Result<(&'a Module, Vec<String>)> {
    let folder = folder.trim().replace('\\', "/");
    let folder = folder.trim_matches('/');
    if Path::new(folder)
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
        || folder.contains(['<', '>', ':', '"', '|', '?', '*'])
    {
        bail!("{folder:?} is not a folder inside the project");
    }
    module_of(modules, folder).with_context(|| {
        format!(
            "The folder must be inside a module, such as {}",
            modules.first().map_or("Source", |module| &module.folder)
        )
    })
}

fn plan(
    project_dir: &Path,
    engine: &Engine,
    modules: &[Module],
    graph: Option<&TargetExport>,
    taken: &TakenNames,
    request: &Request,
) -> Result<Plan> {
    let (module, inside) = find_module(modules, &request.folder)?;
    check_name(&request.name)?;
    let parent = &request.parent;
    let class_name = format!("{}{}", parent.prefix(), request.name);
    let stem = parent.file_stem(&request.name);
    let (header_folder, source_folder) = place(module, &inside);
    let file = |folder: &[String], extension: &str| {
        format!("{}/{stem}.{extension}", join(&module.folder, folder))
    };
    let header = file(&header_folder, "h");
    let source = file(&source_folder, "cpp");
    for path in [&header, &source] {
        if project_dir.join(path).exists() {
            bail!("{path} already exists");
        }
    }
    if matches!(parent.kind, ParentKind::Class | ParentKind::Interface) {
        if let Some(other) = taken.classes.get(&request.name.to_lowercase()) {
            bail!("{other} already exists, and Unreal ignores the prefix when comparing names");
        }
        if let Some(other) = taken.headers.get(&format!("{stem}.h").to_lowercase()) {
            bail!("Unreal needs header names to be unique, and {other} already exists");
        }
    }

    let mut warnings = Vec::new();
    if parent.in_project && parent.module != module.name && !parent.is_exported {
        warnings.push(format!(
            "{} is not exported from {}, so {} can't link to it. Add {}_API to its declaration.",
            parent.name,
            parent.module,
            module.name,
            parent.module.to_uppercase()
        ));
    }
    let mut changes = Vec::new();
    for (name, access) in parent.access(project_dir, engine, graph, &header) {
        match access {
            Access::Available => {}
            Access::Addable(plan) => changes.push(format!("Will {}", plan.description)),
            Access::Unavailable => warnings.push(format!(
                "{}.Build.cs may need the module {name}, and Wu can't add it. \
                 Add it if the build can't find the parent class.",
                module.name
            )),
        }
    }
    Ok(Plan {
        class_name,
        header,
        source,
        changes,
        warnings,
    })
}

fn create(
    project: &Project,
    engine: &Engine,
    modules: &[Module],
    request: &Request,
    plan: &Plan,
) -> Result<Vec<CreatedFile>> {
    let (module, _) = find_module(modules, &plan.header)?;
    let copyright = fs::read_to_string(project.dir.join("Config/DefaultGame.ini"))
        .ok()
        .and_then(|contents| copyright_notice(&contents));
    let templates = engine.root.join("Engine/Content/Editor/Templates");
    let mut files = Vec::new();
    for (path, extension) in [(&plan.header, "h"), (&plan.source, "cpp")] {
        let template = templates.join(format!(
            "{}.{extension}.template",
            request.parent.template()
        ));
        let template = fs::read_to_string(&template)
            .with_context(|| format!("reading {}", template.display()))?;
        let (contents, line, column) =
            fill_template(&template, module, request, plan, copyright.as_deref());
        files.push((project.dir.join(path), contents, line, column));
    }

    let mut created = Vec::new();
    for (path, contents, line, column) in files {
        if let Err(error) = write_new(&path, &contents) {
            for CreatedFile { path, .. } in &created {
                fs::remove_file(path)
                    .with_context(|| format!("removing {} after: {error:#}", path.display()))?;
            }
            return Err(error);
        }
        created.push(CreatedFile { path, line, column });
    }
    Ok(created)
}

/// Adds the parent's modules to `Build.cs`, one at a time because they can go
/// into the same list.
fn add_modules(
    project_dir: &Path,
    engine: &Engine,
    graph: Option<&TargetExport>,
    request: &Request,
    plan: &Plan,
) -> Result<()> {
    for _ in &plan.changes {
        let next = request
            .parent
            .access(project_dir, engine, graph, &plan.header)
            .into_iter()
            .find_map(|(_, access)| match access {
                Access::Addable(plan) => Some(plan),
                Access::Available | Access::Unavailable => None,
            });
        if let Some(next) = next {
            next.apply()?;
        }
    }
    Ok(())
}

/// Fails rather than replace a file that appeared since the check.
fn write_new(path: &Path, contents: &str) -> Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    }
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut file| file.write_all(contents.as_bytes()))
        .with_context(|| format!("writing {}", path.display()))
}

fn copyright_notice(ini: &str) -> Option<String> {
    let mut in_section = false;
    for line in ini.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line == "[/Script/EngineSettings.GeneralProjectSettings]";
        } else if in_section
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "CopyrightNotice"
        {
            let value = value.trim().trim_matches('"');
            return (!value.is_empty()).then(|| value.to_string());
        }
    }
    None
}

/// Returns the file, and where its cursor goes.
fn fill_template(
    template: &str,
    module: &Module,
    request: &Request,
    plan: &Plan,
    copyright: Option<&str>,
) -> (String, usize, usize) {
    const CURSOR: &str = "%CURSORFOCUSLOCATION%";
    let parent = &request.parent;
    let include = |path: &str| {
        if path.is_empty() {
            String::new()
        } else {
            format!("#include \"{path}\"")
        }
    };
    let inside: Vec<String> = plan
        .header
        .get(module.folder.len()..)
        .unwrap_or("")
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect();
    let is_private = inside
        .first()
        .is_some_and(|first| first.eq_ignore_ascii_case("Private"));
    let replacements = [
        (
            "%COPYRIGHT_LINE%",
            copyright.map_or(String::new(), |notice| format!("// {notice}")),
        ),
        ("%BASE_CLASS_INCLUDE_DIRECTIVE%", include(parent.include())),
        (
            "%MY_HEADER_INCLUDE_DIRECTIVE%",
            include(&include_in_module(&inside)),
        ),
        (
            "%CLASS_MODULE_API_MACRO%",
            if is_private {
                String::new()
            } else {
                format!("{}_API ", module.name.to_uppercase())
            },
        ),
        (
            "%UCLASS_SPECIFIER_LIST%",
            match parent.kind {
                ParentKind::Interface => "MinimalAPI".to_string(),
                _ => String::new(),
            },
        ),
        ("%UNPREFIXED_CLASS_NAME%", request.name.clone()),
        ("%PREFIXED_CLASS_NAME%", plan.class_name.clone()),
        ("%PREFIXED_BASE_CLASS_NAME%", parent.cpp_name().to_string()),
        ("%MODULE_NAME%", module.name.clone()),
        ("%PCH_INCLUDE_DIRECTIVE%", String::new()),
        ("%ADDITIONAL_INCLUDE_DIRECTIVES%", String::new()),
        ("%EVENTUAL_CONSTRUCTOR_DECLARATION%", String::new()),
        ("%EVENTUAL_CONSTRUCTOR_DEFINITION%", String::new()),
        ("%CLASS_PROPERTIES%", String::new()),
        ("%CLASS_FUNCTION_DECLARATIONS%", String::new()),
        ("%ADDITIONAL_MEMBER_DEFINITIONS%", String::new()),
    ];

    let mut lines: Vec<String> = Vec::new();
    for line in template.lines() {
        let mut filled = line.to_string();
        for (placeholder, value) in &replacements {
            filled = filled.replace(placeholder, value);
        }
        if filled.trim().is_empty() {
            // Placeholders for what the wizard leaves out take their line along.
            let is_repeated = lines.last().is_none_or(|previous| previous.is_empty());
            if line.contains('%') || is_repeated {
                continue;
            }
            filled.clear();
        } else if filled.trim_start().starts_with('}')
            && lines.last().is_some_and(|previous| previous.is_empty())
        {
            lines.pop();
        }
        filled.truncate(filled.trim_end().len());
        lines.push(filled);
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }

    let mut cursor = (0, 0);
    for (index, line) in lines.iter_mut().enumerate() {
        if let Some(column) = line.find(CURSOR) {
            cursor = (index, column);
            *line = line.replace(CURSOR, "");
        }
    }
    let newline = if template.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let contents = lines.join(newline) + newline;
    (contents, cursor.0, cursor.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Written for these tests; the real ones are the engine's.
    const HEADER_TEMPLATE: &str = "%COPYRIGHT_LINE%\r\n\r\n#pragma once\r\n\r\n%BASE_CLASS_INCLUDE_DIRECTIVE%\r\n#include \"%UNPREFIXED_CLASS_NAME%.generated.h\"\r\n\r\nUCLASS(%UCLASS_SPECIFIER_LIST%)\r\nclass %CLASS_MODULE_API_MACRO%%PREFIXED_CLASS_NAME% : public %PREFIXED_BASE_CLASS_NAME%\r\n{\r\n\tGENERATED_BODY()\r\n\t\r\n\t%CLASS_PROPERTIES%\r\n\t%CLASS_FUNCTION_DECLARATIONS%\r\n};\r\n";
    const SOURCE_TEMPLATE: &str = "%COPYRIGHT_LINE%\r\n\r\n%PCH_INCLUDE_DIRECTIVE%\r\n%MY_HEADER_INCLUDE_DIRECTIVE%\r\n%ADDITIONAL_INCLUDE_DIRECTIVES%\r\n\r\nvoid %PREFIXED_CLASS_NAME%::BeginPlay()\r\n{\r\n\tSuper::BeginPlay();\r\n\t%CURSORFOCUSLOCATION%\r\n}\r\n";

    struct Fixture {
        directory: tempfile::TempDir,
        project: Project,
        engine: Engine,
        modules: Vec<Module>,
    }

    fn fixture() -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let write = |path: &str, contents: &str| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        };
        write("Game/Shooter.uproject", "{}");
        write(
            "Game/Source/Shooter/Shooter.Build.cs",
            r#"public class Shooter : ModuleRules
{
	public Shooter(ReadOnlyTargetRules Target) : base(Target)
	{
		PublicDependencyModuleNames.AddRange(new string[] { "Core", "Engine" });
		// PrivateDependencyModuleNames.AddRange(new string[] { "Slate", "SlateCore" });
	}
}
"#,
        );
        for module in ["Engine", "UMG", "Slate", "SlateCore"] {
            write(
                &format!("UE/Engine/Source/Runtime/{module}/{module}.Build.cs"),
                "",
            );
        }
        write("Game/Source/Shooter/Public/Weapon.h", "");
        write("Game/Source/AnEditor/AnEditor.Build.cs", "");
        write("Game/Plugins/Loot/Source/Loot/Loot.Build.cs", "");
        write(
            "Game/Config/DefaultGame.ini",
            "[Other]\nCopyrightNotice=No\n[/Script/EngineSettings.GeneralProjectSettings]\nCopyrightNotice=Me, 2027\n",
        );
        write(
            "UE/Engine/Build/Build.version",
            r#"{"MajorVersion": 5, "MinorVersion": 9}"#,
        );
        for name in ["ActorClass", "UObjectClass"] {
            let templates = "UE/Engine/Content/Editor/Templates";
            write(&format!("{templates}/{name}.h.template"), HEADER_TEMPLATE);
            write(&format!("{templates}/{name}.cpp.template"), SOURCE_TEMPLATE);
        }
        let project = Project::locate(&root.join("Game")).unwrap();
        let engine = Engine::at(&root.join("UE")).unwrap();
        let modules = find_modules(&project);
        Fixture {
            directory,
            project,
            engine,
            modules,
        }
    }

    fn actor() -> Parent {
        Parent {
            name: "AActor".into(),
            module: "Engine".into(),
            include: "GameFramework/Actor.h".into(),
            is_exported: true,
            ..Parent::default()
        }
    }

    fn request(name: &str, folder: &str, parent: Parent) -> Request {
        Request {
            id: 1,
            name: name.into(),
            parent,
            folder: folder.into(),
            create: true,
        }
    }

    impl Fixture {
        fn plan(&self, request: &Request) -> Result<Plan> {
            plan(
                &self.project.dir,
                &self.engine,
                &self.modules,
                None,
                &TakenNames::default(),
                request,
            )
        }
    }

    #[test]
    fn finds_modules_with_the_games_own_first() {
        let fixture = fixture();
        let folders: Vec<&str> = fixture
            .modules
            .iter()
            .map(|module| module.folder.as_str())
            .collect();
        assert_eq!(
            folders,
            [
                "Source/Shooter",
                "Source/AnEditor",
                "Plugins/Loot/Source/Loot"
            ]
        );
        assert_eq!(fixture.modules[0].default_folder, "Source/Shooter/Public");
        assert_eq!(fixture.modules[1].default_folder, "Source/AnEditor");
    }

    #[test]
    fn places_files_as_unreal_does() {
        let fixture = fixture();
        let placed = |folder: &str| {
            let plan = fixture.plan(&request("Door", folder, actor())).unwrap();
            (plan.header, plan.source)
        };
        let expected = |header: &str, source: &str| (header.to_string(), source.to_string());
        let split = expected(
            "Source/Shooter/Public/Door.h",
            "Source/Shooter/Private/Door.cpp",
        );
        assert_eq!(placed("Source/Shooter"), split);
        assert_eq!(placed("Source\\Shooter\\Public\\"), split);
        assert_eq!(
            placed("Source/Shooter/Public/Props"),
            expected(
                "Source/Shooter/Public/Props/Door.h",
                "Source/Shooter/Private/Props/Door.cpp"
            )
        );
        assert_eq!(
            placed("Source/Shooter/Private/Props"),
            expected(
                "Source/Shooter/Private/Props/Door.h",
                "Source/Shooter/Private/Props/Door.cpp"
            )
        );
        assert_eq!(
            placed("Source/AnEditor"),
            expected("Source/AnEditor/Door.h", "Source/AnEditor/Door.cpp")
        );
        assert!(
            fixture
                .plan(&request("Door", "Source", actor()))
                .is_err_and(|error| error.to_string().contains("inside a module"))
        );
        for outside in ["Source/Shooter/../..", "Source/Shooterish", "Source/Sh:x"] {
            assert!(fixture.plan(&request("Door", outside, actor())).is_err());
        }
    }

    #[test]
    fn rejects_names_that_unreal_would() {
        let fixture = fixture();
        for name in ["", "1Door", "My Door", "Door!", "Weapon"] {
            assert!(
                fixture
                    .plan(&request(name, "Source/Shooter", actor()))
                    .is_err(),
                "{name}"
            );
        }
        let taken = TakenNames {
            classes: [("character".to_string(), "ACharacter".to_string())].into(),
            headers: [("hitresult.h".to_string(), "HitResult.h".to_string())].into(),
        };
        for name in ["Character", "HitResult"] {
            let request = request(name, "Source/Shooter", actor());
            assert!(
                plan(
                    &fixture.project.dir,
                    &fixture.engine,
                    &fixture.modules,
                    None,
                    &taken,
                    &request
                )
                .is_err()
            );
        }
    }

    #[test]
    fn writes_both_files() {
        let fixture = fixture();
        let engine_source = fixture.engine.root.join("Engine/Source/Runtime");
        let parent = Parent {
            header: normalize(&engine_source.join("Engine/Classes/GameFramework/Actor.h")),
            ..actor()
        };
        let request = request("Door", "Source/Shooter/Public/Props", parent);
        let plan = fixture.plan(&request).unwrap();
        assert!(plan.warnings.is_empty());
        let created = create(
            &fixture.project,
            &fixture.engine,
            &fixture.modules,
            &request,
            &plan,
        )
        .unwrap();
        let read = |index: usize| fs::read_to_string(&created[index].path).unwrap();
        assert_eq!(
            read(0),
            "// Me, 2027\r\n\r\n#pragma once\r\n\r\n#include \"GameFramework/Actor.h\"\r\n#include \"Door.generated.h\"\r\n\r\nUCLASS()\r\nclass SHOOTER_API ADoor : public AActor\r\n{\r\n\tGENERATED_BODY()\r\n};\r\n"
        );
        assert_eq!(
            read(1),
            "// Me, 2027\r\n\r\n#include \"Props/Door.h\"\r\n\r\nvoid ADoor::BeginPlay()\r\n{\r\n\tSuper::BeginPlay();\r\n\t\r\n}\r\n"
        );
        assert_eq!((created[1].line, created[1].column), (7, 1));
        // The files are there now, so the same request must not replace them.
        assert!(
            create(
                &fixture.project,
                &fixture.engine,
                &fixture.modules,
                &request,
                &plan
            )
            .is_err()
        );
        assert!(read(0).starts_with("// Me"));
    }

    #[test]
    fn removes_the_header_when_the_source_cannot_be_written() {
        let fixture = fixture();
        let request = request("Door", "Source/AnEditor", actor());
        let plan = fixture.plan(&request).unwrap();
        fs::write(fixture.project.dir.join(&plan.source), "mine").unwrap();
        let result = create(
            &fixture.project,
            &fixture.engine,
            &fixture.modules,
            &request,
            &plan,
        );
        assert!(result.is_err());
        assert!(!fixture.project.dir.join(&plan.header).exists());
        assert_eq!(
            fs::read_to_string(fixture.project.dir.join(&plan.source)).unwrap(),
            "mine"
        );
    }

    #[test]
    fn adds_the_modules_of_the_parent() {
        let fixture = fixture();
        let engine_source = fixture.engine.root.join("Engine/Source/Runtime");
        let build_file = fixture.project.dir.join("Source/Shooter/Shooter.Build.cs");
        let before = fs::read_to_string(&build_file).unwrap();
        let widget = Parent {
            name: "UUserWidget".into(),
            module: "UMG".into(),
            header: normalize(&engine_source.join("UMG/Public/Blueprint/UserWidget.h")),
            is_exported: true,
            ..Parent::default()
        };
        // Named in a comment only, as in Unreal's own template.
        let slate = Parent {
            kind: ParentKind::SlateWidget,
            ..Parent::default()
        };
        for (parent, folder, changes, added) in [
            (
                widget,
                "Source/Shooter/Public",
                &["Will add module UMG to Shooter.Build.cs"][..],
                "{ \"Core\", \"Engine\", \"UMG\" }",
            ),
            (
                slate,
                "Source/Shooter/Private",
                &[
                    "Will add module SlateCore to Shooter.Build.cs",
                    "Will add module Slate to Shooter.Build.cs",
                ],
                "Add(\"SlateCore\");\n\t\tPrivateDependencyModuleNames.Add(\"Slate\");",
            ),
        ] {
            fs::write(&build_file, &before).unwrap();
            let request = request("Menu", folder, parent);
            let plan = fixture.plan(&request).unwrap();
            assert_eq!(plan.changes, changes);
            assert!(plan.warnings.is_empty());
            assert_eq!(fs::read_to_string(&build_file).unwrap(), before);
            add_modules(&fixture.project.dir, &fixture.engine, None, &request, &plan).unwrap();
            let after = fs::read_to_string(&build_file).unwrap();
            assert!(after.contains(added), "{after}");
            assert!(fixture.plan(&request).unwrap().changes.is_empty());
        }
    }

    #[test]
    fn warns_about_what_will_not_link() {
        let fixture = fixture();
        let hidden = Parent {
            name: "ULoot".into(),
            module: "Loot".into(),
            header: normalize(
                &fixture
                    .project
                    .dir
                    .join("Plugins/Loot/Source/Loot/Public/L.h"),
            ),
            in_project: true,
            ..Parent::default()
        };
        let mut editor = request("Menu", "Source/AnEditor", hidden);
        let plan = fixture.plan(&editor).unwrap();
        assert!(plan.warnings[0].contains("LOOT_API"));
        // That Build.cs has no constructor to add a module to.
        assert!(plan.warnings[1].contains("AnEditor.Build.cs may need the module Loot"));
        assert!(plan.changes.is_empty());
        editor.folder = "Source/Shooter".into();
        assert_eq!(fixture.plan(&editor).unwrap().changes.len(), 1);
    }

    #[test]
    fn lists_classes_that_can_be_parents() {
        let fixture = fixture();
        let engine_source = fixture.engine.root.join("Engine/Source/Runtime/Engine");
        fs::create_dir_all(engine_source.join("Classes/Things")).unwrap();
        fs::create_dir_all(engine_source.join("Private")).unwrap();
        fs::write(
            engine_source.join("Classes/Things/Thing.h"),
            "UCLASS(Blueprintable, meta=(X=\"Y\"), minimalapi)
            class UThing : public UObject, public IOther { GENERATED_BODY() };
            UCLASS() class ENGINE_API AExported : public AActor { GENERATED_BODY() };
            UCLASS() class UHidden : public UObject { GENERATED_BODY() };
            UCLASS(MinimalAPI) class USealed final : public UObject { GENERATED_BODY() };
            UCLASS(MinimalAPI) class UDEPRECATED_Old : public UObject { GENERATED_BODY() };
            UINTERFACE(MinimalAPI) class UOther : public UInterface { GENERATED_BODY() };
            class ENGINE_API FPlain { };",
        )
        .unwrap();
        fs::write(
            engine_source.join("Private/Inner.h"),
            "UCLASS(MinimalAPI) class UInner : public UObject { };",
        )
        .unwrap();
        fs::write(
            fixture.project.dir.join("Source/Shooter/Public/Weapon.h"),
            "UCLASS() class UWeapon : public UObject { GENERATED_BODY() };",
        )
        .unwrap();

        let plugin = fixture.engine.root.join("Engine/Source/Graph/Source");
        fs::create_dir_all(plugin.join("Public")).unwrap();
        fs::write(plugin.join("ReplicationGraph.Build.cs"), "").unwrap();
        fs::write(
            plugin.join("Public/Graph.h"),
            "UCLASS(MinimalAPI) class UZGraph : public UObject { };",
        )
        .unwrap();

        let index_of = |folder: PathBuf, name: &str| {
            let directory = fixture.directory.path().join("index");
            let mut index = Index::open(vec![folder], directory, name.into());
            assert!(index.saved_at().is_none());
            let refreshed = index.start_refresh().run(false, &|_, _| {}).unwrap();
            index.finish_refresh(refreshed).unwrap();
            assert!(index.saved_at().is_some());
            index
        };
        let engine = index_of(fixture.engine.root.join("Engine/Source"), "engine");
        let classes: Vec<Parent> = engine
            .symbols_flagged(UNREAL_CLASS)
            .iter()
            .filter_map(|found| engine_parent(found, &mut Modules::default()))
            .collect();
        let classes = sorted(classes);
        let names: Vec<&str> = classes.iter().map(|class| class.name.as_str()).collect();
        assert_eq!(names, ["AExported", "UThing", "UZGraph"]);
        assert_eq!(classes[1].base, "UObject");
        assert_eq!(classes[1].module, "Engine");
        assert_eq!(classes[1].include, "Things/Thing.h");
        assert_eq!(classes[2].module, "ReplicationGraph");
        assert_eq!(classes[2].include, "Graph.h");

        let mut taken = TakenNames::default();
        taken.add(&engine);
        assert!(taken.classes.contains_key("sealed"));
        assert!(taken.headers.contains_key("thing.h"));

        let own = index_of(fixture.project.dir.join("Source"), "game");
        let own: Vec<Parent> = own
            .symbols_flagged(UNREAL_CLASS)
            .iter()
            .filter_map(|found| project_parent(found, &fixture.project.dir, &fixture.modules))
            .collect();
        assert_eq!(own[0].include, "Weapon.h");
        assert_eq!(own[0].module, "Shooter");
        assert!(own[0].in_project && !own[0].is_exported);
    }
}
