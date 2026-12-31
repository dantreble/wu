//! `wu-unreal index`: builds the code index outside the editor, and answers
//! single queries from it for checking.

use crate::code_index::resolver::{Document, Resolver, Target};
use crate::code_index::scanner::column_at;
use crate::code_index::{CodeIndex, Found, Index, normalize, read_source};
use crate::engine;
use crate::project::Project;
use anyhow::{Context as _, Result, bail};
use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(clap::Args)]
pub struct IndexArgs {
    /// A .uproject file, or a directory that contains one.
    #[arg(default_value = ".")]
    project: PathBuf,
    /// Engine root. Overrides EngineAssociation.
    #[arg(long)]
    engine: Option<PathBuf>,
    /// Index these folders instead of a project and its engine.
    #[arg(long, value_name = "FOLDER")]
    folder: Vec<PathBuf>,
    /// Read every file again, even if the saved index is current.
    #[arg(long)]
    force: bool,
    /// Print symbols matching a name.
    #[arg(long, value_name = "NAME")]
    search: Option<String>,
    /// Print the definition of the name at a position. Lines and columns start at 1.
    #[arg(long, value_name = "FILE:LINE:COLUMN")]
    definition: Option<String>,
    /// Print the uses of the name at a position.
    #[arg(long, value_name = "FILE:LINE:COLUMN")]
    references: Option<String>,
    /// Answer `definition FILE:LINE:COLUMN` and `references …` lines from stdin.
    #[arg(long)]
    batch: bool,
}

/// The index of the given folders, or of the project here and its engine.
pub fn open_for(
    project: &Path,
    engine_root: Option<&Path>,
    folders: &[PathBuf],
) -> Result<CodeIndex> {
    if folders.is_empty() {
        let project = Project::locate(project)?;
        let engine = engine::resolve(&project, engine_root)?;
        return open(&project, &engine.root);
    }
    let folders = folders
        .iter()
        .map(std::path::absolute)
        .collect::<std::io::Result<Vec<_>>>()?;
    Ok(CodeIndex {
        indexes: vec![open_folders(folders, "folders")?],
    })
}

/// The project's index, and the engine's, which other projects share.
pub fn open(project: &Project, engine_root: &Path) -> Result<CodeIndex> {
    let source_folders = |root: &Path| {
        ["Source", "Plugins", "Platforms"]
            .iter()
            .map(|folder| root.join(folder))
            .filter(|folder| folder.is_dir())
            .collect::<Vec<_>>()
    };
    Ok(CodeIndex {
        indexes: vec![
            open_folders(source_folders(&project.dir), &project.name)?,
            open_folders(source_folders(&engine_root.join("Engine")), "engine")?,
        ],
    })
}

fn open_folders(folders: Vec<PathBuf>, label: &str) -> Result<Index> {
    let directory = dirs::cache_dir()
        .context("no user cache folder")?
        .join("wu-unreal/index");
    let key: String = folders
        .iter()
        .map(|folder| normalize(folder).to_lowercase() + "\n")
        .collect();
    // FNV-1a: the name must stay the same between versions of Rust.
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let label: String = label
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect();
    Ok(Index::open(
        folders,
        directory,
        format!("{label}-{hash:016x}"),
    ))
}

pub fn run(args: IndexArgs) -> Result<()> {
    let mut index = open_for(&args.project, args.engine.as_deref(), &args.folder)?;
    for index in &mut index.indexes {
        let started = Instant::now();
        let refreshed = index.start_refresh().run(args.force, &|_, _| {})?;
        index.finish_refresh(refreshed)?;
        let statistics = index.statistics();
        eprintln!(
            "{} files, {} symbols, {} names, {:.1} MB on disk, {} changed files in memory, {:.2} s",
            statistics.files,
            statistics.symbols,
            statistics.names,
            statistics.bytes_on_disk as f64 / 1e6,
            statistics.changed_files,
            started.elapsed().as_secs_f64(),
        );
    }
    index.prepare()?;

    if let Some(query) = &args.search {
        for found in index.search(query, 50) {
            println!("{}", describe(&found));
        }
    }
    if let Some(position) = &args.definition {
        print_answer(&index, "definition", position)?;
    }
    if let Some(position) = &args.references {
        print_answer(&index, "references", position)?;
    }
    if args.batch {
        for line in std::io::stdin().lock().lines() {
            let line = line?;
            let Some((kind, position)) = line.split_once(' ') else {
                bail!("expected `definition FILE:LINE:COLUMN`, got {line:?}");
            };
            println!("> {line}");
            print_answer(&index, kind, position)?;
        }
    }
    Ok(())
}

fn describe(found: &Found) -> String {
    let symbol = &found.symbol;
    let separator = if symbol.container.is_empty() {
        ""
    } else {
        "::"
    };
    format!(
        "{}:{}:{} {:?} {}{separator}{}",
        found.path,
        symbol.line + 1,
        symbol.column + 1,
        symbol.kind,
        symbol.container,
        symbol.name,
    )
}

fn print_answer(index: &CodeIndex, kind: &str, position: &str) -> Result<()> {
    let mut parts = position.rsplitn(3, ':');
    let column: usize = parts.next().context("no column")?.parse()?;
    let line: usize = parts.next().context("no line")?.parse()?;
    let path = Path::new(parts.next().context("no file")?);
    let source = read_source(path).with_context(|| format!("reading {}", path.display()))?;
    let line_start: usize = source
        .split_inclusive(|byte| *byte == b'\n')
        .take(line.saturating_sub(1))
        .map(<[u8]>::len)
        .sum();
    let document = Document::new(normalize(path).into(), source);
    let Some(token) = document.token_at(line_start + column.saturating_sub(1)) else {
        return Ok(());
    };
    match kind {
        "definition" => match Resolver::new(index).definitions(&document, token) {
            Some(Target::Symbols(found)) => {
                for found in found {
                    println!("{}", describe(&found));
                }
            }
            Some(Target::Local(declaration)) => {
                let token = document.token(declaration).context("no such token")?;
                println!(
                    "{}:{}:{} Local",
                    document.path,
                    token.line + 1,
                    column_at(&document.source, token.start) + 1
                );
            }
            None => {}
        },
        "references" => {
            for reference in index.references(&document, token) {
                println!(
                    "{}:{}:{}{}",
                    reference.path,
                    reference.line + 1,
                    reference.column + 1,
                    if reference.is_certain { "" } else { " unsure" }
                );
            }
        }
        _ => bail!("unknown query {kind:?}"),
    }
    Ok(())
}
