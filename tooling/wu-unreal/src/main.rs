//! `wu-unreal`: open Unreal Engine projects in Wu.

mod asset;
mod blueprint_files;
mod blueprint_results;
mod build_files;
mod build_rules;
mod clangd_proxy;
mod code_index;
mod cpp_symbols;
mod engine;
mod engine_database;
mod engine_index;
mod files;
mod index_command;
mod index_scope;
mod integration;
mod lsp;
mod missing_includes;
mod missing_modules;
mod modules;
mod naming;
mod new_class;
mod project;
mod property_redirects;
mod setup;
mod shader_server;
mod shared_pch;
mod specifiers;

use anyhow::Result;
use clap::{Parser, Subcommand};
use engine::Platform;
use index_scope::IndexScope;
use project::Project;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "wu-unreal", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Args)]
struct ProjectArgs {
    /// A .uproject file, or a directory that contains one.
    #[arg(default_value = ".")]
    project: PathBuf,
    /// Engine root (the folder that contains `Engine/`). Overrides EngineAssociation.
    /// Also read from WU_UNREAL_ENGINE.
    #[arg(long)]
    engine: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Commands {
    /// Set up the project for Wu, open it, then build the clangd compile database.
    Open {
        #[command(flatten)]
        project: ProjectArgs,
        /// Do not generate compile_commands.json.
        #[arg(long)]
        no_compile_db: bool,
        /// Which files clangd indexes.
        #[arg(long, value_enum, default_value_t)]
        index: IndexScope,
        /// Switch what indexes the code: `wu` reads it as text in seconds,
        /// `clangd` compiles every file. New projects use `wu`; others keep
        /// theirs until changed.
        #[arg(long, value_enum)]
        indexer: Option<setup::Indexer>,
        /// Warn about C++ names that do not follow Unreal's conventions. New
        /// projects do; others keep their choice until changed.
        #[arg(long, value_enum)]
        naming_warnings: Option<setup::Switch>,
        /// Also open the engine folder in the window. Needs a Wu with
        /// `language_servers_for_folders`; older ones start a second clangd for it.
        #[arg(long)]
        engine_folder: bool,
    },
    /// Write .wu/tasks.json, debug.json, settings.json, .clangd and compile_commands.json.
    Setup {
        #[command(flatten)]
        project: ProjectArgs,
        /// Regenerate compile_commands.json even when it looks current.
        #[arg(long)]
        force: bool,
        /// Pick up added and changed source files, and print a line once Unreal's
        /// generated headers are up to date. Used by `wu-unreal clangd`.
        #[arg(long, hide = true)]
        refresh: bool,
        #[arg(long)]
        no_compile_db: bool,
        /// Which files clangd indexes.
        #[arg(long, value_enum, default_value_t)]
        index: IndexScope,
        /// Switch what indexes the code: `wu` reads it as text in seconds,
        /// `clangd` compiles every file. New projects use `wu`; others keep
        /// theirs until changed.
        #[arg(long, value_enum)]
        indexer: Option<setup::Indexer>,
        /// Warn about C++ names that do not follow Unreal's conventions. New
        /// projects do; others keep their choice until changed.
        #[arg(long, value_enum)]
        naming_warnings: Option<setup::Switch>,
        #[arg(long, short)]
        quiet: bool,
    },
    /// Print the engine a project uses.
    Engine {
        #[command(flatten)]
        project: ProjectArgs,
    },
    /// List the engines registered on this machine.
    Engines,
    /// Install the WuSourceCodeAccess plugin into the project, so the Unreal
    /// Editor opens code in Wu.
    InstallPlugin {
        #[command(flatten)]
        project: ProjectArgs,
        /// Also select Wu as your source code editor for this project.
        #[arg(long)]
        make_default: bool,
    },
    /// Add "Open with Wu" to the Explorer menu of .uproject files (Windows).
    Register,
    /// Remove the "Open with Wu" Explorer verb (Windows).
    Unregister,
    /// Build or query wu's own index of the project's and engine's code, which
    /// needs no compile database.
    Index(index_command::IndexArgs),
    /// Run clangd on stdio for the open files only, and answer for the rest of
    /// the code from wu's own index. Everything after `--` goes to clangd.
    Clangd(clangd_proxy::ClangdArgs),
    /// Create a class for Wu's New Unreal Class dialog, which starts this and
    /// exchanges JSON lines with it.
    #[command(hide = true)]
    NewClass(new_class::NewClassArgs),
    /// Run the Unreal specifier language server on stdio (started by the Wu extension).
    Lsp,
    /// Run the shader language server on stdio (started by the Wu extension).
    Shaders,
}

fn main() {
    if let Err(error) = run(Cli::parse()) {
        eprintln!("wu-unreal: {error:#}");
        // When started from Explorer, keep the console open long enough to read.
        if std::env::args().nth(1).as_deref() == Some("open") {
            std::thread::sleep(std::time::Duration::from_secs(10));
        }
        std::process::exit(1);
    }
}

fn load(args: &ProjectArgs) -> Result<(Project, engine::Engine)> {
    let project = Project::locate(&args.project)?;
    let engine = engine::resolve(&project, args.engine.as_deref())?;
    Ok((project, engine))
}

fn run(cli: Cli) -> Result<()> {
    let platform = Platform::host();
    match cli.command {
        Commands::Open {
            project,
            no_compile_db,
            index,
            indexer,
            naming_warnings,
            engine_folder,
        } => {
            let (project, engine) = load(&project)?;
            eprintln!(
                "Opening {} (Unreal Engine {} at {})",
                project.name,
                engine.version(),
                engine.root.display()
            );
            let mut options = setup::SetupOptions {
                platform,
                force_compile_database: false,
                refresh_sources: false,
                skip_compile_database: true,
                index_scope: index,
                quiet: false,
                indexer,
                naming_warnings,
            };
            // Project files first so Wu sees tasks and settings on open…
            setup::run(&project, &engine, &options)?;
            let engine_dir = engine.root.join("Engine");
            let mut folders = vec![project.dir.as_path()];
            if engine_folder {
                folders.push(engine_dir.as_path());
            }
            integration::launch_wu(&folders)?;
            // …then the slow part, which clangd picks up when it lands.
            if !no_compile_db {
                options.skip_compile_database = false;
                setup::run(&project, &engine, &options)?;
            }
            Ok(())
        }
        Commands::Setup {
            project,
            force,
            refresh,
            no_compile_db,
            index,
            indexer,
            naming_warnings,
            quiet,
        } => {
            let (project, engine) = load(&project)?;
            setup::run(
                &project,
                &engine,
                &setup::SetupOptions {
                    platform,
                    force_compile_database: force,
                    refresh_sources: refresh,
                    skip_compile_database: no_compile_db,
                    index_scope: index,
                    quiet,
                    indexer,
                    naming_warnings,
                },
            )
        }
        Commands::Engine { project } => {
            let (project, engine) = load(&project)?;
            println!("project: {}", project.uproject.display());
            println!("engine:  {}", engine.root.display());
            println!(
                "version: {}{}",
                engine.version(),
                if engine.is_source_build {
                    " (source build)"
                } else {
                    ""
                }
            );
            for target in &project.targets {
                println!("target:  {} ({:?})", target.name, target.kind);
            }
            Ok(())
        }
        Commands::Engines => {
            for (id, root) in engine::registered_source_builds() {
                print_engine(&id, &root);
            }
            for version in launcher_versions() {
                print_engine(&format!("UE_{version}"), &version_root(&version));
            }
            Ok(())
        }
        Commands::InstallPlugin {
            project,
            make_default,
        } => {
            let project = Project::locate(&project.project)?;
            let path = integration::install_plugin(&project, platform, make_default)?;
            println!("Installed {}", path.display());
            if project.is_code_project() {
                println!(
                    "Build the editor target once, then pick Wu under Editor Preferences > Source Code."
                );
            } else {
                println!(
                    "This is a Blueprint-only project: the editor will offer to compile the plugin on next launch (needs a C++ toolchain)."
                );
            }
            Ok(())
        }
        Commands::Register => register(),
        Commands::Unregister => unregister(),
        Commands::Index(args) => index_command::run(args),
        Commands::Clangd(args) => clangd_proxy::run(args),
        Commands::NewClass(args) => new_class::run(args),
        Commands::Lsp => lsp::serve(),
        Commands::Shaders => shader_server::serve(),
    }
}

fn print_engine(id: &str, root: &Path) {
    match engine::Engine::at(root) {
        Ok(engine) => println!(
            "{id}\t{}\t{}{}",
            engine.version(),
            engine.root.display(),
            if engine.is_source_build {
                "\t(source)"
            } else {
                ""
            }
        ),
        Err(_) => println!("{id}\t?\t{} (missing)", root.display()),
    }
}

/// Launcher versions worth probing; `resolve` does the real lookup.
fn launcher_versions() -> Vec<String> {
    (0..=9)
        .map(|minor| format!("5.{minor}"))
        .chain((25..=27).map(|minor| format!("4.{minor}")))
        .filter(|version| {
            version_root(version)
                .join("Engine/Build/Build.version")
                .exists()
        })
        .collect()
}

fn version_root(version: &str) -> PathBuf {
    engine::find_by_association(version).unwrap_or_default()
}

#[cfg(windows)]
fn register() -> Result<()> {
    integration::register_shell_verb()?;
    println!("Added \"Open with Wu\" to the context menu of .uproject files.");
    Ok(())
}

#[cfg(windows)]
fn unregister() -> Result<()> {
    integration::unregister_shell_verb()?;
    println!("Removed \"Open with Wu\".");
    Ok(())
}

#[cfg(not(windows))]
fn register() -> Result<()> {
    anyhow::bail!("`register` is Windows-only; on macOS/Linux run `wu-unreal open <project>`")
}

#[cfg(not(windows))]
fn unregister() -> Result<()> {
    anyhow::bail!("`unregister` is Windows-only")
}
