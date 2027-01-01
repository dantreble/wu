#![allow(clippy::disallowed_methods, reason = "tooling is exempt")]

//! Shows Blueprint usages in Wu and opens them in the Unreal Editor. Wu can only
//! list places in text files, so each asset gets a text file that lists what it
//! uses. The file depends on the asset alone, so results of an earlier search
//! stay right.

use crate::asset::{Asset, Member, MemberUse, short_name};
use crate::blueprint_files::AssetUsages;
use crate::engine::{self, Platform};
use crate::integration;
use crate::project::Project;
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// Wu opens files with this extension through `OPEN_COMMAND`.
const EXTENSION: &str = "blueprint-usages";
pub const OPEN_COMMAND: &str = "unreal.openBlueprint";
const TITLE: &str = "Blueprint usages in ";
const NODE_SEPARATOR: &str = " · ";

/// Lines and columns count from zero, and columns in UTF-16 units.
#[derive(Debug, PartialEq)]
struct Place {
    line: usize,
    start: usize,
    end: usize,
}

/// Writes the text files and returns the LSP locations of the usages.
pub fn locations(project_dir: &Path, usages: &[AssetUsages]) -> Result<Vec<Value>> {
    let mut locations = Vec::new();
    for usage in usages {
        let Listing { text, places, .. } = render(usage);
        let path = project_dir.join(".wu/blueprint-usages").join(format!(
            "{}.{EXTENSION}",
            usage.package.trim_start_matches('/')
        ));
        if fs::read_to_string(&path).ok().as_ref() != Some(&text) {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        }
        let uri = file_uri(&path);
        locations.extend(places.iter().map(|place| {
            json!({
                "uri": uri,
                "range": {
                    "start": { "line": place.line, "character": place.start },
                    "end": { "line": place.line, "character": place.end },
                },
            })
        }));
    }
    Ok(locations)
}

#[derive(Default)]
struct Listing {
    text: String,
    lines: usize,
    places: Vec<Place>,
}

impl Listing {
    fn line(&mut self, text: &str) {
        self.text.push_str(text);
        self.text.push('\n');
        self.lines += 1;
    }

    fn usage(&mut self, before: &str, name: &str, after: &str, is_match: bool) {
        if is_match {
            let start = before.encode_utf16().count();
            self.places.push(Place {
                line: self.lines,
                start,
                end: start + name.encode_utf16().count(),
            });
        }
        self.line(&format!("{before}{name}{after}"));
    }
}

fn render(usages: &AssetUsages) -> Listing {
    let Asset {
        classes,
        types,
        members,
    } = &usages.asset;
    let asset_name = usages.package.rsplit('/').next().unwrap_or_default();
    let mut listing = Listing::default();
    listing.line(&format!("{TITLE}{}.{asset_name}", usages.package));

    for (index, class) in classes.iter().enumerate() {
        listing.usage(
            "Inherits from ",
            short_name(&class.parent),
            "",
            usages.classes.contains(&index),
        );
    }
    for (index, path) in types.iter().enumerate() {
        if !classes.iter().any(|class| class.parent == *path) {
            listing.usage(
                "Refers to ",
                short_name(path),
                "",
                usages.types.contains(&index),
            );
        }
    }

    let mut locations: BTreeMap<&str, Vec<(usize, &Member)>> = BTreeMap::new();
    for (index, member) in members.iter().enumerate() {
        locations
            .entry(&member.location)
            .or_default()
            .push((index, member));
    }
    for (location, members) in locations {
        listing.line("");
        listing.line(location);
        for (index, member) in members {
            let usage = match member.usage {
                MemberUse::Calls => "Calls",
                MemberUse::Implements => "Implements",
                MemberUse::Reads => "Reads",
                MemberUse::Writes => "Sets",
                MemberUse::Dispatcher => "Uses event dispatcher",
                MemberUse::SetsDefault => "Changes default of",
            };
            let owner = member
                .owner
                .as_ref()
                .map(|owner| format!("{}.", short_name(owner)))
                .unwrap_or_default();
            let node = member
                .node
                .as_ref()
                .map(|node| format!("{NODE_SEPARATOR}{node}"))
                .unwrap_or_default();
            listing.usage(
                &format!("  {usage} {owner}"),
                &member.name,
                &node,
                usages.members.contains(&index),
            );
        }
    }
    listing
}

/// The asset, and the graph node on the line if there is one, as Unreal paths.
fn target(text: &str, line: usize) -> Result<(String, Option<String>)> {
    let lines: Vec<&str> = text.lines().collect();
    let asset = lines
        .first()
        .and_then(|title| title.strip_prefix(TITLE))
        .context("not a list of Blueprint usages")?;
    let node = lines.get(line).and_then(|text| {
        let (_, node) = text.strip_prefix("  ")?.rsplit_once(NODE_SEPARATOR)?;
        let graph = lines
            .get(..line)?
            .iter()
            .rev()
            .find(|line| !line.starts_with(' '))?;
        Some(format!("{asset}:{graph}.{node}"))
    });
    Ok((asset.to_string(), node))
}

/// Opens the usage on a line of one of the text files in the Unreal Editor,
/// starting it if needed. Returns what to tell the user, if anything.
pub fn open(project: &Project, file: &Path, line: usize) -> Result<Option<String>> {
    let text = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let (asset, node) = target(&text, line)?;
    ensure!(
        integration::is_plugin_current(project),
        "To open Blueprints from Wu, run `wu-unreal install-plugin \"{}\"`, build the editor target and restart Unreal.",
        project.uproject.display()
    );
    let running = running_editor(project);
    let editor = match running {
        Some(_) => None,
        None => {
            let platform = Platform::host();
            let editor = engine::resolve(project, None)?.editor_executable(platform, "Development");
            if !editor.exists() {
                bail!(
                    "The Unreal Editor is not built yet: {} does not exist.",
                    editor.display()
                );
            }
            Some(editor)
        }
    };

    let requests = project.dir.join("Saved/Wu/Open");
    fs::create_dir_all(&requests)?;
    if editor.is_some() {
        // Left over from an editor that closed before it got to them.
        for request in fs::read_dir(&requests)? {
            fs::remove_file(request?.path())?;
        }
    }
    let name = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros();
    let temporary = requests.join(format!("{name}.tmp"));
    fs::write(
        &temporary,
        format!("{asset}\n{}\n", node.unwrap_or_default()),
    )?;
    if let Some(process) = running {
        allow_foreground(process);
    }
    // The plugin only looks at finished requests.
    fs::rename(&temporary, requests.join(format!("{name}.request")))?;

    let Some(editor) = editor else {
        return Ok(None);
    };
    Command::new(&editor)
        .arg(&project.uproject)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("starting {}", editor.display()))?;
    Ok(Some(format!(
        "Starting Unreal to open {}.",
        short_name(&asset)
    )))
}

/// Process id of the editor that has the project open. The plugin writes it, and
/// it stays behind when the editor crashes.
fn running_editor(project: &Project) -> Option<u32> {
    let id = fs::read_to_string(project.dir.join("Saved/Wu/editor.pid")).ok()?;
    let id: u32 = id.trim().parse().ok()?;
    let output = if cfg!(windows) {
        Command::new("tasklist")
            .args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {id}")])
            .output()
    } else {
        Command::new("ps")
            .args(["-o", "comm=", "-p", &id.to_string()])
            .output()
    };
    match output {
        Ok(output) => {
            let name = String::from_utf8_lossy(&output.stdout).into_owned();
            (name.contains("UnrealEditor") || name.contains("UE4Editor")).then_some(id)
        }
        Err(error) => {
            eprintln!("wu-unreal: looking for the Unreal Editor: {error}");
            None
        }
    }
}

/// Windows lets a program come forward only if the one in front allows it.
#[cfg(windows)]
fn allow_foreground(process: u32) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn AllowSetForegroundWindow(process: u32) -> i32;
    }
    // SAFETY: It takes a number and touches no memory of ours.
    if unsafe { AllowSetForegroundWindow(process) } == 0 {
        eprintln!("wu-unreal: Unreal may open the Blueprint behind Wu");
    }
}

#[cfg(not(windows))]
fn allow_foreground(_process: u32) {}

fn file_uri(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file://");
    if !path.starts_with('/') {
        uri.push('/');
    }
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/:-_.~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asset::GeneratedClass;

    fn usages() -> AssetUsages {
        let member =
            |usage, name: &str, owner: Option<&str>, location: &str, node: Option<&str>| Member {
                usage,
                name: name.into(),
                owner: owner.map(Into::into),
                location: location.into(),
                node: node.map(Into::into),
            };
        AssetUsages {
            package: "/Game/Doors/BP_Door".into(),
            asset: Asset {
                classes: vec![GeneratedClass {
                    name: "BP_Door_C".into(),
                    parent: "/Script/Game.Door".into(),
                }],
                types: vec!["/Script/Game.Door".into(), "/Script/Game.Key".into()],
                members: vec![
                    member(
                        MemberUse::Calls,
                        "Open",
                        Some("/Script/Game.Openable"),
                        "EventGraph",
                        Some("K2Node_CallFunction_1"),
                    ),
                    member(
                        MemberUse::Calls,
                        "Öffnen",
                        None,
                        "Outer.Inner",
                        Some("K2Node_CallFunction_1"),
                    ),
                    member(
                        MemberUse::SetsDefault,
                        "Speed",
                        None,
                        "Default__BP_Door_C",
                        None,
                    ),
                ],
            },
            classes: vec![0],
            types: Vec::new(),
            members: vec![0, 1, 2],
        }
    }

    #[test]
    fn lists_usages_and_finds_their_nodes_again() {
        let listing = render(&usages());
        assert_eq!(
            listing.text,
            "Blueprint usages in /Game/Doors/BP_Door.BP_Door\n\
             Inherits from Door\n\
             Refers to Key\n\
             \n\
             Default__BP_Door_C\n  \
               Changes default of Speed\n\
             \n\
             EventGraph\n  \
               Calls Openable.Open · K2Node_CallFunction_1\n\
             \n\
             Outer.Inner\n  \
               Calls Öffnen · K2Node_CallFunction_1\n"
        );
        let lines: Vec<&str> = listing.text.lines().collect();
        let names: Vec<String> = listing
            .places
            .iter()
            .map(|place| {
                lines[place.line]
                    .chars()
                    .skip(place.start)
                    .take(place.end - place.start)
                    .collect()
            })
            .collect();
        assert_eq!(names, ["Door", "Speed", "Open", "Öffnen"]);

        let asset = "/Game/Doors/BP_Door.BP_Door";
        let open = |line| target(&listing.text, line).unwrap();
        assert_eq!(open(0), (asset.into(), None));
        assert_eq!(open(1), (asset.into(), None));
        assert_eq!(open(5), (asset.into(), None));
        assert_eq!(
            open(8),
            (
                asset.into(),
                Some(format!("{asset}:EventGraph.K2Node_CallFunction_1"))
            )
        );
        assert_eq!(
            open(11),
            (
                asset.into(),
                Some(format!("{asset}:Outer.Inner.K2Node_CallFunction_1"))
            )
        );
        assert_eq!(open(99), (asset.into(), None));
        assert!(target("something else", 0).is_err());
    }

    #[test]
    fn writes_locations() {
        let dir = tempfile::tempdir().unwrap();
        let locations = locations(dir.path(), &[usages()]).unwrap();
        assert_eq!(locations.len(), 4);
        assert!(
            dir.path()
                .join(".wu/blueprint-usages/Game/Doors/BP_Door.blueprint-usages")
                .exists()
        );
        assert_eq!(
            file_uri(Path::new(r"F:\My Game\é.x")),
            "file:///F:/My%20Game/%C3%A9.x"
        );
    }

    #[test]
    fn asks_for_the_plugin_and_a_built_editor() {
        let dir = tempfile::tempdir().unwrap();
        let engine = dir.path().join("UE");
        fs::create_dir_all(engine.join("Engine/Build")).unwrap();
        fs::write(
            engine.join("Engine/Build/Build.version"),
            r#"{"MajorVersion": 5, "MinorVersion": 9}"#,
        )
        .unwrap();
        let game = dir.path().join("Game");
        fs::create_dir(&game).unwrap();
        fs::write(
            game.join("Game.uproject"),
            json!({ "EngineAssociation": engine }).to_string(),
        )
        .unwrap();
        let project = Project::locate(&game).unwrap();
        locations(&project.dir, &[usages()]).unwrap();
        let file = project
            .dir
            .join(".wu/blueprint-usages/Game/Doors/BP_Door.blueprint-usages");

        let error = open(&project, &file, 8).unwrap_err().to_string();
        assert!(error.contains("install-plugin"), "{error}");
        integration::install_plugin(&project, Platform::host(), false).unwrap();
        let error = open(&project, &file, 8).unwrap_err().to_string();
        assert!(error.contains("not built"), "{error}");
        assert!(!project.dir.join("Saved/Wu/Open").exists());
    }
}
