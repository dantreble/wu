//! Finds the Blueprints that use a C++ symbol by reading the project's assets.
//! What each asset uses is kept in a file, so that nothing stays in memory
//! between searches and later searches read only the assets that changed.
//!
//! `find` is the whole interface: another source of usages, such as a running
//! Unreal Editor, only has to return the same `Usages`.

use crate::asset::{self, Asset, short_name};
use crate::cpp_symbols::{Inherits, Symbol, Types};
use crate::files;
use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::{self, BufRead as _, BufReader, BufWriter, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Raise this when what is read from an asset changes.
const CACHE_VERSION: u32 = 1;
/// Results are written out after this many assets.
const BATCH: usize = 256;

pub struct AssetUsages {
    /// Such as `/Game/Doors/BP_Door`.
    pub package: String,
    pub asset: Asset,
    /// Indexes into the asset's classes, types and members.
    pub classes: Vec<usize>,
    pub types: Vec<usize>,
    pub members: Vec<usize>,
}

#[derive(Default)]
pub struct Usages {
    pub assets: Vec<AssetUsages>,
    /// Assets that could not be read, and why.
    pub unreadable: Vec<(String, String)>,
}

pub fn find(project_dir: &Path, symbol: &Symbol, types: &Types) -> Result<Usages> {
    let cache = refresh(project_dir)?;
    let mut parents = HashMap::new();
    for entry in cache.entries()? {
        let entry = entry?;
        for class in entry.asset.classes {
            parents.insert(format!("{}.{}", entry.package, class.name), class.parent);
        }
    }

    let search = Search {
        symbol,
        types,
        parents,
    };
    let mut usages = Usages::default();
    for entry in cache.entries()? {
        let entry = entry?;
        if let Some(error) = entry.error {
            usages.unreadable.push((entry.package, error));
            continue;
        }
        let found = search.usages(entry.package, entry.asset);
        if !(found.classes.is_empty() && found.types.is_empty() && found.members.is_empty()) {
            usages.assets.push(found);
        }
    }
    Ok(usages)
}

struct Search<'a> {
    symbol: &'a Symbol,
    types: &'a Types,
    /// Parents of all Blueprint classes, by path.
    parents: HashMap<String, String>,
}

impl Search<'_> {
    fn usages(&self, package: String, asset: Asset) -> AssetUsages {
        let mut classes = Vec::new();
        let mut types = Vec::new();
        let mut members = Vec::new();
        match self.symbol {
            Symbol::Type(name) => {
                classes = positions(&asset.classes, |class| self.is_a(&class.parent, name));
                types = positions(&asset.types, |path| short_name(path) == name);
                if !classes.is_empty() {
                    // The parent is always among the types.
                    types.clear();
                }
            }
            Symbol::Member { name, owners } => {
                members = positions(&asset.members, |member| {
                    if member.name != *name {
                        return false;
                    }
                    let own_class = asset
                        .classes
                        .first()
                        .map(|class| format!("{package}.{}", class.name));
                    member
                        .owner
                        .as_ref()
                        .or(own_class.as_ref())
                        .is_some_and(|class| owners.iter().any(|owner| self.is_a(class, owner)))
                });
            }
        }
        AssetUsages {
            package,
            asset,
            classes,
            types,
            members,
        }
    }

    fn is_a(&self, class_path: &str, ancestor: &str) -> bool {
        let mut class_path = class_path;
        // Damaged assets could make the parents a loop.
        for _ in 0..64 {
            if class_path.starts_with("/Script/") {
                return match self.types.inherits(short_name(class_path), ancestor) {
                    Inherits::Yes => true,
                    Inherits::No => false,
                    // An engine symbol, reached through engine classes. The name
                    // matches already, and hiding a usage is worse than showing
                    // one of a same-named member.
                    Inherits::Unknown => matches!(self.symbol, Symbol::Member { .. }),
                };
            }
            let Some(parent) = self.parents.get(class_path) else {
                return false;
            };
            class_path = parent;
        }
        false
    }
}

fn positions<T>(items: &[T], matches: impl Fn(&T) -> bool) -> Vec<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| matches(item))
        .map(|(index, _)| index)
        .collect()
}

#[derive(PartialEq, Serialize, Deserialize)]
struct Header {
    version: u32,
    /// Decides what is kept of assets that are not Blueprints.
    modules: Vec<String>,
    /// Of the names, sizes and times of all assets. Always of the same length.
    fingerprint: String,
}

/// A line of the cache.
#[derive(Serialize, Deserialize)]
struct Entry {
    package: String,
    size: u64,
    modified: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Asset::is_empty")]
    asset: Asset,
}

/// The start of an `Entry`, to compare it without building the rest.
#[derive(Deserialize)]
struct EntryKey {
    package: String,
    size: u64,
    modified: u64,
}

#[derive(Hash)]
struct AssetFile {
    package: String,
    path: PathBuf,
    size: u64,
    modified: u64,
}

struct Cache {
    path: PathBuf,
}

impl Cache {
    fn lines(&self) -> Result<(Header, impl Iterator<Item = io::Result<String>> + use<>)> {
        let file =
            File::open(&self.path).with_context(|| format!("opening {}", self.path.display()))?;
        let mut lines = BufReader::new(file).lines();
        let header = lines.next().context("the usage cache is empty")??;
        Ok((serde_json::from_str(&header)?, lines))
    }

    fn entries(&self) -> Result<impl Iterator<Item = Result<Entry>> + use<>> {
        let (_, lines) = self.lines()?;
        Ok(lines.map(|line| Ok(serde_json::from_str(&line?)?)))
    }
}

fn refresh(project_dir: &Path) -> Result<Cache> {
    let mut modules = Vec::new();
    let mut plugins = Vec::new();
    collect_modules(project_dir, &mut modules, &mut plugins);
    let files = asset_files(project_dir, &plugins);
    let mut hasher = DefaultHasher::new();
    files.hash(&mut hasher);
    let header = Header {
        version: CACHE_VERSION,
        modules,
        fingerprint: format!("{:016x}", hasher.finish()),
    };

    let cache = Cache {
        path: project_dir.join(".wu/blueprint-usages.jsonl"),
    };
    match cache.lines() {
        Ok((existing, _)) if existing == header => return Ok(cache),
        _ => {}
    }
    match update(&cache, &cache.path, &header, &files) {
        Ok(()) => Ok(cache),
        Err(error) => {
            // The project may be read-only, or its drive full.
            let mut hasher = DefaultHasher::new();
            project_dir.hash(&mut hasher);
            let fallback = Cache {
                path: std::env::temp_dir()
                    .join(format!("wu-blueprint-usages-{:x}.jsonl", hasher.finish())),
            };
            eprintln!(
                "wu-unreal: {error:#}; using {} instead",
                fallback.path.display()
            );
            update(&fallback, &fallback.path, &header, &files)?;
            Ok(fallback)
        }
    }
}

/// Writes the cache for `files`, taking over what `previous` holds of them.
fn update(previous: &Cache, path: &Path, header: &Header, files: &[AssetFile]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    let result = write_entries(previous, &temporary, header, files).and_then(|()| {
        fs::rename(&temporary, path)?;
        Ok(())
    });
    if result.is_err()
        && temporary.exists()
        && let Err(error) = fs::remove_file(&temporary)
    {
        eprintln!("wu-unreal: removing {}: {error}", temporary.display());
    }
    result.with_context(|| format!("writing {}", path.display()))
}

fn write_entries(
    previous: &Cache,
    path: &Path,
    header: &Header,
    files: &[AssetFile],
) -> Result<()> {
    let project_modules: HashSet<String> = header.modules.iter().cloned().collect();
    let mut previous = previous
        .lines()
        .ok()
        .filter(|(existing, _)| {
            existing.version == header.version && existing.modules == header.modules
        })
        .map(|(_, lines)| lines)
        .into_iter()
        .flatten()
        // A damaged cache only means reading more assets again.
        .map_while(|line| {
            let line = line.ok()?;
            let key: EntryKey = serde_json::from_str(&line).ok()?;
            Some((key, line))
        })
        .peekable();

    let mut writer = BufWriter::new(File::create(path)?);
    let mut retry = false;
    serde_json::to_writer(&mut writer, header)?;
    writer.write_all(b"\n")?;
    for batch in files.chunks(BATCH) {
        // Both are sorted by package.
        let known: Vec<Option<String>> = batch
            .iter()
            .map(|file| {
                while previous
                    .next_if(|(key, _)| key.package < file.package)
                    .is_some()
                {}
                previous
                    .next_if(|(key, _)| key.package == file.package)
                    .filter(|(key, _)| key.size == file.size && key.modified == file.modified)
                    .map(|(_, line)| line)
            })
            .collect();
        let work: Vec<(&AssetFile, Option<String>)> = batch.iter().zip(known).collect();
        let lines = files::parallel_map(&work, |(file, known)| match known {
            Some(line) => Ok((line.clone(), false)),
            None => read_entry(file, &project_modules),
        });
        for line in lines {
            let (line, failed) = line?;
            retry |= failed;
            writer.write_all(line.as_bytes())?;
            writer.write_all(b"\n")?;
        }
    }
    let mut file = writer.into_inner().map_err(|error| error.into_error())?;
    if retry {
        // A fingerprint that never matches makes the next search try again.
        let header = Header {
            version: header.version,
            modules: header.modules.clone(),
            fingerprint: "-".repeat(header.fingerprint.len()),
        };
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&serde_json::to_vec(&header)?)?;
    }
    Ok(())
}

/// Returns the cache line, and whether the file itself could not be read.
fn read_entry(file: &AssetFile, project_modules: &HashSet<String>) -> Result<(String, bool)> {
    let (asset, error, failed) = match asset::read(&file.path, project_modules) {
        Ok(asset) => (asset, None, false),
        Err(error) => {
            // Unreal may be saving the asset right now.
            let failed = error.downcast_ref::<io::Error>().is_some();
            (Asset::default(), Some(format!("{error:#}")), failed)
        }
    };
    let entry = Entry {
        package: file.package.clone(),
        size: file.size,
        modified: if failed { 0 } else { file.modified },
        error,
        asset,
    };
    Ok((serde_json::to_string(&entry)?, failed))
}

/// Finds the C++ modules of the project, and the folders of its plugins.
fn collect_modules(project_dir: &Path, modules: &mut Vec<String>, plugins: &mut Vec<PathBuf>) {
    let mut found = Vec::new();
    files::collect(&project_dir.join("Source"), &["cs"], &mut found);
    files::collect(&project_dir.join("Plugins"), &["cs", "uplugin"], &mut found);
    for path in found {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if let Some(module) = name.strip_suffix(".Build.cs") {
            modules.push(module.to_string());
        } else if name.ends_with(".uplugin") {
            plugins.push(path);
        }
    }
    modules.sort();
    modules.dedup();
}

fn asset_files(project_dir: &Path, plugins: &[PathBuf]) -> Vec<AssetFile> {
    // Unreal mounts a plugin's content under the plugin's name.
    let mut roots = vec![("Game".to_string(), project_dir.join("Content"))];
    for plugin in plugins {
        if let (Some(name), Some(dir)) = (
            plugin.file_stem().and_then(|name| name.to_str()),
            plugin.parent(),
        ) {
            roots.push((name.to_string(), dir.join("Content")));
        }
    }
    let mut files = Vec::new();
    for (mount, content) in roots {
        files::visit(&content, &["uasset", "umap"], &mut |entry| {
            let path = entry.path();
            let Ok(relative) = path.strip_prefix(&content) else {
                return;
            };
            let mut package = format!("/{mount}");
            for part in relative.with_extension("").components() {
                package.push('/');
                package.push_str(&part.as_os_str().to_string_lossy());
            }
            // Windows already has this from listing the folder, except for links.
            let metadata = match entry.metadata() {
                Ok(metadata) if !metadata.is_symlink() => Ok(metadata),
                _ => fs::metadata(&path),
            };
            // Deleted since the folder was listed.
            let Ok(metadata) = metadata else {
                return;
            };
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |time| time.as_micros() as u64);
            files.push(AssetFile {
                package,
                path,
                size: metadata.len(),
                modified,
            });
        });
    }
    files.sort_by(|a, b| a.package.cmp(&b.package));
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asset::tests::blueprint;

    const HEADERS: &str = "UCLASS() class ADoor : public AActor { GENERATED_BODY()
        UFUNCTION() void Open(); UPROPERTY() float Speed; };
        UCLASS() class AWindow : public AActor { GENERATED_BODY()
        UFUNCTION() void Open(); };";

    struct Game {
        dir: tempfile::TempDir,
        types: Types,
    }

    impl Game {
        fn new() -> Self {
            let game = Self {
                dir: tempfile::tempdir().unwrap(),
                types: Types::default(),
            };
            game.write("Source/Game/Game.Build.cs", b"");
            game.write("Source/Game/Doors.h", HEADERS.as_bytes());
            game.write("Plugins/Extra/Extra.uplugin", b"{}");
            for (path, name, parent) in [
                ("Content/Doors/BP_Door", "BP_Door", ("Game", "Door")),
                (
                    "Plugins/Extra/Content/BP_Child",
                    "BP_Child",
                    ("/Game/Doors/BP_Door", "BP_Door_C"),
                ),
                ("Content/BP_Window", "BP_Window", ("Game", "Window")),
            ] {
                game.write(
                    &format!("{path}.uasset"),
                    &blueprint(1018, name, parent, "Open", "Speed"),
                );
            }
            Self {
                types: Types::scan(game.dir.path()),
                ..game
            }
        }

        fn write(&self, path: &str, contents: &[u8]) {
            let path = self.dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }

        fn find(&self, symbol: Symbol) -> Usages {
            find(self.dir.path(), &symbol, &self.types).unwrap()
        }

        fn member(&self, name: &str, owner: &str) -> Vec<String> {
            packages(&self.find(Symbol::Member {
                name: name.into(),
                owners: vec![owner.into()],
            }))
        }
    }

    fn packages(usages: &Usages) -> Vec<String> {
        usages
            .assets
            .iter()
            .map(|asset| asset.package.clone())
            .collect()
    }

    #[test]
    fn follows_blueprint_parents_to_the_declaring_class() {
        let game = Game::new();
        assert_eq!(
            game.member("Open", "Door"),
            ["/Extra/BP_Child", "/Game/Doors/BP_Door"]
        );
        assert_eq!(game.member("Open", "Window"), ["/Game/BP_Window"]);
        assert_eq!(
            game.member("Speed", "Door"),
            ["/Extra/BP_Child", "/Game/Doors/BP_Door"]
        );
        let usages = game.find(Symbol::Type("Door".into()));
        assert_eq!(
            packages(&usages),
            ["/Extra/BP_Child", "/Game/Doors/BP_Door"]
        );
        assert!(usages.assets.iter().all(|asset| asset.classes == [0]));
    }

    #[test]
    fn rereads_only_what_changed() {
        let game = Game::new();
        assert_eq!(game.member("Open", "Door").len(), 2);
        let cache = game.dir.path().join(".wu/blueprint-usages.jsonl");
        // Entries that are taken over keep this edit.
        let marked = fs::read_to_string(&cache)
            .unwrap()
            .replace("EventGraph", "Marked");
        fs::write(&cache, marked).unwrap();

        game.write(
            "Content/BP_Window.uasset",
            &blueprint(1018, "BP_Window", ("Game", "Window"), "Close", "Speed"),
        );
        game.write(
            "Content/BP_New.uasset",
            &blueprint(1018, "BP_New", ("Game", "Door"), "Open", "Speed"),
        );
        fs::remove_file(
            game.dir
                .path()
                .join("Plugins/Extra/Content/BP_Child.uasset"),
        )
        .unwrap();
        assert_eq!(
            game.member("Open", "Door"),
            ["/Game/BP_New", "/Game/Doors/BP_Door"]
        );
        assert!(game.member("Open", "Window").is_empty());
        let updated = fs::read_to_string(&cache).unwrap();
        assert_eq!(updated.matches("Marked").count(), 1);
        assert_eq!(updated.matches("EventGraph").count(), 2);

        fs::write(&cache, "damaged").unwrap();
        assert_eq!(game.member("Open", "Door").len(), 2);
    }

    #[test]
    fn reports_unreadable_assets_and_works_without_a_cache_folder() {
        let game = Game::new();
        game.write("Content/Broken.uasset", b"version https://git-lfs");
        // A file where the cache folder should be.
        game.write(".wu", b"");
        let usages = game.find(Symbol::Type("Door".into()));
        assert_eq!(usages.assets.len(), 2);
        assert_eq!(usages.unreadable.len(), 1);
        assert_eq!(usages.unreadable[0].0, "/Game/Broken");
    }
}
