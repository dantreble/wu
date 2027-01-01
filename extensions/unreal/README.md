# Unreal Engine support for Wu

Open a `.uproject` in Wu and get an Unreal workflow built for a text
editor: engine discovery, clangd with UnrealBuildTool's compile
database, build configurations as tasks, debugging, specifier
completion, and "open in IDE" from the Unreal Editor.

It comes in three pieces:

| Piece | Where | What it does |
| --- | --- | --- |
| `unreal` extension | `extensions/unreal` | Completion and hover docs for `UCLASS`/`UPROPERTY`/`UFUNCTION`/`meta=(...)` specifiers (via `wu-unreal lsp`), reflection snippets (`uclass`, `uprop`, `ufunc`, `urpc`, `ulog`, …), and JSON schemas for `.uproject`/`.uplugin`. |
| `wu-unreal` helper | `tooling/wu-unreal` | Finds the engine, writes the project model (`.wu/tasks.json`, `.wu/debug.json`, `.wu/settings.json`, `.clangd`), generates `compile_commands.json`, opens Wu, and runs the specifier language server. |
| `WuSourceCodeAccess` plugin | `tooling/wu-unreal/unreal-plugin` | Unreal Editor plugin: double-clicking a C++ class, "Open Source Code" and compile errors open in Wu, in the project's window. |

To change this code, start with `tooling/wu-unreal/DEVELOPMENT.md`.

## Install

On Windows, a package made with `script/package-unreal.ps1` needs no Rust: unzip
it and run `install.cmd`, then skip to step 3. To install from source:

1. Install the helper (needs Rust):

   ```sh
   cargo install --path tooling/wu-unreal
   ```

2. Install the extension: in Wu, run `wu: install dev extension` and pick
   `extensions/unreal`.

3. Optional, Windows: add **Open with Wu** to the Explorer menu of `.uproject` files:

   ```sh
   wu-unreal register
   ```

4. Optional: make the Unreal Editor open code in Wu:

   ```sh
   wu-unreal install-plugin path/to/Game.uproject --make-default
   ```

   Then build the editor target once. You can switch editors any time under
   **Editor Preferences → General → Source Code → Source Code Editor**.

## Open a project

```sh
wu-unreal open path/to/Game.uproject
```

This resolves the engine, writes the project files, opens Wu on the project
folder, then runs UnrealBuildTool's `GenerateClangDatabase` mode. clangd picks
up `compile_commands.json` when it lands. Later opens skip the database when no
`.uproject`, `*.Build.cs`, `*.Target.cs` or `.uplugin` changed since.

### What clangd indexes

`--index` picks which `.cpp` files go into the compile database clangd
indexes. Engine headers are always indexed through your includes, so
go-to-declaration into the engine works with every scope.

| Scope | Indexes | Use it for |
| --- | --- | --- |
| `dependencies` (default) | Your modules, their direct dependencies, then public dependencies of those: every engine API your code can see. | Navigating into engine function bodies without indexing unrelated plugins. |
| `project` | Your source and project plugins only. | Fastest index; engine bodies are not indexed. |
| `target` | Everything the editor target builds. | Searching references across the whole engine. |

UnrealBuildTool's full output and module graph (`-Mode=JsonExport`) are kept
in `.wu/compile-database/`, so switching scope only re-filters: it takes
seconds and does not rerun UnrealBuildTool. After narrowing the scope, delete
`.cache/clangd` once so clangd drops the index for files it no longer needs.

An engine from the Epic Games Launcher ships its modules prebuilt, so
UnrealBuildTool lists only your project's files. wu-unreal adds the engine's
`.cpp` files itself: one response file per module in
`.wu/compile-database/engine/`, built from your project's compiler flags, the
module's include paths in the module graph, and the `Definitions` and
precompiled-header wrappers the engine ships for each module. The only line
clangd cannot resolve in those files is the final `#include "X.gen.cpp"`,
because launcher installs do not include generated `.cpp` files.

As in Unreal's unity builds, clangd indexes these files merged, about 384 KB at
a time, so it reads the shared headers once per group instead of once per file.
To stop clangd also indexing them one by one, setup adds a rule for that engine
folder to your clangd user config (`%LOCALAPPDATA%\clangd\config.yaml` on
Windows), after anything you already have there. Nothing is written to the
engine. The rule applies to every project you open with clangd on that engine;
delete it to undo.

The engine is outside your project folder, where clangd would ignore the
project's compile database, so `.wu/settings.json` starts clangd with
`--compile-commands-dir=.`. If you set that option yourself, setup keeps yours.

It also sets `--background-index-priority=normal`, because clangd's default
priority barely progresses on Windows, and `-j=6` to limit memory. The index is
saved to disk, so later opens only index what changed. Lower `-j` to use less
memory, or use `--index project` to skip engine `.cpp` files.

clangd indexes in random order, so on a new project setup first leaves the
merged engine files out. The extension's language server adds them once your own
files are indexed, and clangd starts on them at your next edit or file open.

`wu-unreal open --engine-folder` also shows the engine in the file tree. Its
files use the project's clangd (`language_servers_for_folders`), so there is
no second index in memory. That setting needs a Wu built from this fork.

### Engine discovery

Same order UnrealVersionSelector uses:

- `--engine <root>` or `WU_UNREAL_ENGINE`.
- `EngineAssociation` is empty: the engine tree the project sits in.
- `EngineAssociation` is a path: relative to the project.
- `EngineAssociation` is a GUID or custom name: source builds registered under
  `HKCU\Software\Epic Games\Unreal Engine\Builds` (Windows) or
  `Install.ini` (macOS, Linux).
- `EngineAssociation` is a version (`5.4`): Epic Games Launcher installs from
  `LauncherInstalled.dat`, the `HKLM\SOFTWARE\EpicGames\Unreal Engine\5.4` key,
  then default install folders.

`wu-unreal engines` lists what it finds; `wu-unreal engine <project>` shows the
engine and targets for one project.

## What you get in Wu

**Tasks** (`task: spawn`):

- `UE: Build <Target> (<Configuration>)` for every `*.Target.cs`. Editor
  targets get Development and DebugGame; game, client and server targets also
  get Shipping. Source builds add Debug and Test.
- `UE: Run <Target> (<Configuration>)`, `UE: Run <Editor> standalone game`.
- `UE: Clean …`, `UE: Cook content`, `UE: Package (…, Shipping)`.
- `UE: Refresh project model (compile_commands.json)`.

Build output uses `-FromMsBuild`, so errors are `file(line): error …`.

**Debugging** (`debugger: start`): `UE: Debug <Editor> (<Configuration>)`
builds, then launches the editor under CodeLLDB. On Windows it also:

- loads debug symbols for your project's and its plugins' modules only. LLDB
  otherwise reads the symbols of every engine module, which took about 16 GB
  instead of under 400 MB on a template project;
- turns off LLDB's JIT support, whose hidden breakpoint NVIDIA's shader compiler
  hits for every shader, stalling the editor;
- corrects how optimized code is described, from a copy of the symbols in
  `.wu/debugger/symbols`. LLDB otherwise shows wrong values for parameters, and
  none for numbers held in some registers;
- shows `FString`, `FName`, `TArray`, `TSet` and `TMap` contents;
- shows the name and class of Unreal objects and pointers to them, the label of
  actors, and vectors, rotators and transforms on one line.

To step into an engine module, or set breakpoints in it, load its symbols too. While
the debugger is stopped, enter its name in the debug console:

```
unreal_engine_symbols Engine
```

This works for any engine or engine plugin module, and for several at once. To load
modules in every session, list them in `.wu/debugger/engine-modules.txt`, one name per
line. Each one adds to the debugger's memory use: loading `Engine` took it from about
306 MB to 660 MB on a small project, and to 1.1 GB after some stepping. Its corrected
symbols take as much disk space again. An engine from the Epic Games
Launcher needs its "Editor symbols for debugging" option installed.

Step Into skips members of arrays and smart pointers, and so any function they call,
such as a sort predicate: set a breakpoint there instead. To stop skipping them, enter
`settings set target.process.thread.step-avoid-regexp ^std::` in the debug console.

Source paths are mapped so that breakpoints match: recent engines record files
under `Z:\UEVFS` instead of their real folder.

**Settings** (merged into `.wu/settings.json`, your own keys win):
`Binaries`, `Intermediate`, `DerivedDataCache` and `Saved` are hidden;
`.uproject`/`.uplugin` are JSON with schemas; C++ uses tabs, width 4, per the
Unreal coding standard.

**clangd**: `.clangd` drops MSVC precompiled-header flags clangd can't use,
turns off include-cleaner noise from Unreal's include style, and silences
diagnostics in `*.generated.h`. Delete its first line to keep your edits.

Everything `wu-unreal` owns has a `UE: ` label or the generated marker, so
re-running it replaces its own entries and leaves yours alone.

## Limits

These need Wu itself to change, not an extension:

- No Blueprint usages or Blueprint-aware find references.
- No build-configuration dropdown in the toolbar: use the task picker.
- `SaveAllOpenDocuments` before hot reload / Live Coding is not supported,
  so save in Wu before compiling from the editor.
- Debugging MSVC builds goes through LLDB's PDB support, which is weaker than
  the Visual Studio debugger. Calling functions in watches (`Tags.Num()`) fails,
  and arrays and sets with inline allocators are not formatted.
- In `Development` builds the compiler drops some variables entirely, and those
  show as unavailable. Use the `DebugGame` scenario to see them all.
- On Windows, breakpoints and stepping work in your project's code and in the engine
  modules you load symbols for. Frames of other engine modules show names only, and
  those can be the nearest exported function. To load all symbols, copy the debug
  scenario under a label without `UE: ` and delete its `unreal_project_symbols` line.
