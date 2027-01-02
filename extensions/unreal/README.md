# Unreal Engine support for Wu

Open a `.uproject` in Wu and get an Unreal workflow built for a text
editor: engine discovery, clangd with UnrealBuildTool's compile
database, build configurations as tasks, debugging, specifier
completion, navigation in shaders, Blueprint usages of C++ code, and "open in IDE" from the
Unreal Editor.

It comes in three pieces:

| Piece | Where | What it does |
| --- | --- | --- |
| `unreal` extension | `extensions/unreal` | Completion and hover docs for `UCLASS`/`UPROPERTY`/`UFUNCTION`/`meta=(...)` specifiers (via `wu-unreal lsp`), navigation in shaders (via `wu-unreal shaders`), Blueprint usages in Find All References, reflection snippets (`uclass`, `uprop`, `ufunc`, `urpc`, `ulog`, …), and JSON schemas for `.uproject`/`.uplugin`. |
| `wu-unreal` helper | `tooling/wu-unreal` | Finds the engine, writes the project model (`.wu/tasks.json`, `.wu/debug.json`, `.wu/settings.json`, `.clangd`), generates `compile_commands.json`, opens Wu, and runs the specifier and shader language servers. |
| `WuSourceCodeAccess` plugin | `tooling/wu-unreal/unreal-plugin` | Unreal Editor plugin: double-clicking a C++ class, "Open Source Code" and compile errors open in Wu, in the project's window. It also opens Blueprints picked in Wu. |

To change this code, start with `tooling/wu-unreal/DEVELOPMENT.md`.

## Install

On 64-bit Windows, download `wu-unreal-setup-x86_64.exe` from
[this fork's releases](https://github.com/dantreble/wu/releases) and run it. It needs
no administrator rights, and no Rust or clangd. It is not signed, so Windows may warn
you: choose **More info**, then **Run anyway**. Then skip to step 4. You also need
Unreal Engine and the Visual Studio C++ tools it builds with.

The same release has a zip for PCs that do not allow installers: unzip it and run
`install.cmd`, then skip to step 3. To install from source:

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

This is about clangd's own index, which new projects do not use. The compile
database still decides which files clangd can check when you open them.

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

For an engine built from source, UnrealBuildTool lists the engine's files itself,
and wu-unreal uses their flags as they are.

As in Unreal's unity builds, clangd indexes the engine's files merged, about 384 KB
at a time, so it reads the shared headers once per group instead of once per file.
For an engine built from source this works on Windows only so far. Your own files
are always indexed one by one.
To stop clangd also indexing them one by one, setup adds a rule for that engine
folder to your clangd user config (`%LOCALAPPDATA%\clangd\config.yaml` on
Windows), after anything you already have there. Nothing is written to the
engine. The rule applies to every project you open with clangd on that engine;
delete it to undo.

A normal Unreal build includes a precompiled header in every file, and
UnrealBuildTool leaves it out of the compile database. On Windows setup adds the same
header back for your modules and plugins, so clangd does not report types that your
code gets from it as missing. The project does not need to be built first.

When `wu-unreal` comes with its own clangd, in a `clangd` folder next to it, setup also
prepares that header once for all files. On a UE 5.7 game this took 50 seconds the
first time and 261 MB in `.wu`. Six open files then loaded in 16 to 18 seconds, peaked
at 2.7 GB and settled at about 450 MB. When an engine header changes, files load slowly
until setup runs again. Modules that set `PCHUsage` to `NoPCHs` or `NoSharedPCHs` do not
get the faster loading.

With the clangd that Wu downloads, every file reads the header again: the same six
files took about a minute, peaked at 9 GB and settled at about 800 MB, and used about
1.2 GB after adding an `#include`. Up to 6 files load at once. If opening many tabs runs
out of memory, lower `-j=6` in `.wu/settings.json`: with `-j=2`, they peaked at 3.3 GB.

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

### The Solution view

The file tree opens on **Solution**: your `.uproject`, `Config`, `Content/Python`,
`Platforms`, `Plugins`, `Shaders` and `Source`, then the same folders of the engine.
**All Files** at the top, or `project panel: toggle solution view`, shows the whole
project folder. Hiding only affects the tree: Ctrl+P and project search still find
those files.

The engine is read one folder at a time as you open it, so it costs little memory,
and it stays out of Ctrl+P and project search. Engine files use the project's clangd
(`language_servers_for_folders`).

Inside those folders only known file types are listed, such as C++, shaders, config
and scripts, so assets and stray backups stay out. Files with no extension are always listed,
because some C++ headers have none. Folders with nothing else in them
are left out too. A new file of another type is missing from the tree until you add
its type or switch to All Files.

To show more, edit `.wu/settings.json`: add folders to `solution_view.show`, such as
`"Tools"`, and file types to `solution_view.files`, such as `"*.lua"`. Setup adds its own entries back if you remove them. This needs a Wu built
from this fork.

`wu-unreal open --engine-folder` opens the engine as a second project folder
instead, which also puts it in Ctrl+P and project search.

### wu's own index

New projects use wu's own index instead of clangd's background index. It reads
the code as text, as Rider does, instead of compiling every file. clangd still
runs, but only compiles the files you open: it provides their errors and
completion.

`wu-unreal setup path/to/Game.uproject --indexer clangd` switches a project to
clangd's index, and `--indexer wu` switches it back. Later setups keep the
choice. Reopen the project after switching. wu's index needs clangd installed: if
it is not when you set up a project, setup says so and uses clangd's index until
you switch.

The index covers every header and `.cpp` file in your project and the engine,
except `ThirdParty` folders, whatever the `--index` scope. It answers symbol
search and find references, go to implementation, and go to definition wherever
clangd has not compiled the file yet or only knows the declaration. It is saved
in wu's cache folder, the engine's part is shared between projects, and later
opens only read files that changed.

Indexing starts when the project opens, once you trust it, and not with the first
C++ file: setup puts C++ in `start_language_servers_on_open`, which needs a Wu built
from this fork. Set it to `[]` in `.wu/settings.json` to save the memory until you
open C++.

Reading text has limits:

- Code in every `#if` branch is indexed, including branches your build skips.
- References that cannot be told apart, such as calls through a template
  parameter, are left in, so there can be a few too many.
- Before clangd is ready, a call to an overloaded function can list every
  overload that takes that many arguments.
- Names built inside your own multi-line macros are not found.
- Rename changes every use it is sure of, and says how many it left. Overloads
  with the same name are renamed together. It refuses, and changes nothing, for
  names declared in the engine or while the index is not ready.
- Completion adds types that your file does not include yet, but not functions
  or types inside a namespace. The quick fix covers those too.

The index also adds missing includes. Completing a class adds its header, and
errors about an unknown or incomplete type offer to include it. Private headers
of other modules are never offered.

When the header is in a module your project does not depend on, the same fix adds
the module to `Build.cs`: to the public list for code other modules can include,
otherwise to the private one, and under `Target.bBuildEditor` for editor modules
used by a runtime module. It enables the module's plugin in the `.uproject` or
`.uplugin` if needed. These files are saved right away, so undo does not reach
them. The compile database is then refreshed, and until that finishes the new
include shows as not found. Only your project's own files are changed.

`wu-unreal index path/to/Game.uproject` builds the index and prints its size and
time. Add `--search NAME`, `--definition FILE:LINE:COLUMN` or
`--references FILE:LINE:COLUMN` to ask it directly.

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

**Automation tests**: a run button appears beside `IMPLEMENT_SIMPLE_AUTOMATION_TEST`,
`DEFINE_SPEC` and Unreal's other test macros. It saves, builds the editor target,
then runs that test, or all the tests of a spec, in a new editor and exits with its
result. The same menu can debug it. Close an editor that has Live Coding on first,
or the build fails.

**Live Coding**: with the Unreal Editor plugin installed, files edited in the
project's window are saved when a Live Coding compile starts, without formatting
them. A file that also changed on disk is left alone, and the editor's log says so.
The plugin runs `wu --save-all`, which needs a Wu built from this fork.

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

**Property redirects**: after you rename a `UPROPERTY`, Wu offers to add a
redirect from its old name, so that assets and Blueprints saved before the rename
keep their values. **Add Redirect** opens the change unsaved, like the rename:
save it, and restart the Unreal Editor to load it.

- It goes under `[CoreRedirects]` in the project's `Config/DefaultEngine.ini`, or in
  a project plugin's `Config/Default<Plugin>.ini`.
- Unreal does not follow one redirect to the next. If `A` already redirects to the
  old name, that redirect is changed to lead to the new one. For a plugin's
  property, that includes redirects in the project's `DefaultEngine.ini`.
- A redirect away from the new name is removed, because Unreal would apply it to
  the renamed property too.
- Renaming classes, structs, enums and functions does not offer a redirect.

**Blueprint usages**: Find All References on a `UCLASS`, `USTRUCT`, `UENUM`,
`UFUNCTION` or `UPROPERTY` also lists the Blueprints that use it: child classes,
calls, events, property reads and writes, event dispatchers and changed
defaults. Selecting one opens it in Unreal at the graph node, starting Unreal if
it is not running. The results show where the Blueprint is in Unreal's Content
folder, such as `Content/Doors/`, or `MyPlugin/Content/` for a plugin. Opening
needs the plugin (install step 4) and a Wu built from
this fork; in other builds the result opens as text.

wu-unreal reads the saved assets itself, so Unreal does not have to run. It keeps
nothing in memory between searches: what it read is in
`.wu/blueprint-usages.jsonl`, and later searches only read assets that changed.
The first search reads every asset, and the C++ results wait for it. Also:

- Changes that are not saved in Unreal are missing.
- Assets last saved before Unreal 4.12, or by a version newer than 5.9, cannot be
  read. Wu shows how many were left out.
- Actors placed in levels, and the values changed on them, are not searched.
- Names changed through core redirects are found once the Blueprint is resaved.
- From a use such as `Door->Open()` the type of `Door` is not known, so usages
  of every `Open` in the project are listed. From the declaration, only its own.
- For engine classes, child Blueprints are found only through classes your
  project declares.

**Shaders**: go to definition, Find All References, hover and symbol search work in
`.usf` and `.ush` files, across your project, its plugins and the engine.

- On an `#include`, go to definition opens the file, also for `/Engine/…` and
  `/Plugin/…` paths.
- On a parameter that C++ declares with `SHADER_PARAMETER` and similar macros, or a
  define it sets with `SetDefine`, it goes to that C++ line. This includes members of
  uniform buffers such as `View`. It reads wu's own index, so it needs that index to exist.
- When several shaders declare the same name, files that yours includes come first.

It starts with the first shader you open, reads every shader as text and keeps the
result in memory. Nothing is saved. Limits:

- There is no completion, and no errors are shown.
- Every `#if` branch is read, so a name can have several definitions.
- Names that the engine generates when it compiles, such as most of a material's
  code, and names built inside macros are not found.
- Find All References on a shader name does not search C++, and C++ does not lead to
  shaders yet.

`wu-unreal index path/to/Game.uproject --shaders` shows how many shaders there are
and how long reading them takes.

**Generated code**: Find All References leaves out the `*.gen.cpp` and
`*.generated.h` files that Unreal writes to `Intermediate`.

**Naming conventions**: names that do not follow Unreal's conventions get a warning:
names that start in lower case, booleans without `b`, enums without `E`, and classes and
structs without a prefix. The quick fix renames them everywhere in the project, and
offers a redirect for a `UPROPERTY`.

- The task `UE: Turn off naming warnings`, or `wu-unreal setup --naming-warnings off`,
  turns them off for the project, and later setups keep that.
- Plugins from Epic's store are left out: those with `"Installed": true` or a
  `MarketplaceURL` in their `.uplugin`. Run setup again after adding one.
- Single letters such as `i`, code in `ThirdParty` folders and names made by macros are
  accepted. `// NOLINT` accepts the names on one line.
- A prefix is only checked for being there: `FDoor` for an actor is left to
  UnrealHeaderTool. Booleans declared with `auto` or after a comma are not checked.
- If the project's `.clang-tidy` has its own `readability-identifier-naming` rules, they
  are used instead. Booleans are then not checked.

Extracting an expression to a variable names it after the expression, as in
`ActorLocation` for `GetActorLocation()` and `bIsHidden` for `IsHidden()`, and avoids
names that would hide a member. An extracted function is called `Extracted`.
clangd's refactorings otherwise format the lines around a change in LLVM's style. They
leave those lines alone now, unless the project has a `.clang-format`.

"Replace with deduced type" writes the names that Unreal code uses, such as `FBox`,
`TPair<FName, int32>` and `TMap<FName, int32>::TIterator`. It keeps `auto` and says why
for lambdas, and for types that have no usable name there.
The names of variables, and the check of booleans, need wu's own index
(`--indexer wu`, the default).

**New classes** (`unreal: new class`, or **New Unreal Class…** on a folder in the
project panel): pick a parent under Common Parents or search every Unreal class
your project can derive from under All Parents, then enter a name without its
prefix. The files come from the engine's own class templates and go where the
Unreal Editor would put them: a header in `Public` has its source in the same
folder under `Private`. The dialog starts in the folder you clicked, or the
active file's. It shows both paths. When the parent's module is missing from
`Build.cs`, **Create** adds it, and enables its plugin if needed; the dialog says so
first.

A new class shows errors until Unreal generates its `.generated.h`, and an existing
one when its `UCLASS` or `GENERATED_BODY` moves to another line. On Windows and
Unreal 5.2 or later this takes some ten seconds, and wu starts it by itself: from the
dialog, and when clangd reports such an error in a saved file. Only Unreal's header
tool runs, so your next build does no extra work. The status bar shows **Refreshing
the Unreal project** meanwhile. `unreal: refresh project` does the same by hand. Both
need wu's own indexer; with `--indexer clangd`, build the project and then save a C++
file.

All Parents reads wu's own index, whichever indexer the project uses, so the
first use on an engine that has none takes a minute or more. Close the dialog if
you like; the index is finished anyway. The first class of a project without any
C++ still has to come from the Unreal Editor, which creates the module too.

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

- No build-configuration dropdown in the toolbar: use the task picker.
- Live Coding does not save files in Wu while the editor is paused in the
  debugger, because Unreal skips its hooks then.
- Debugging MSVC builds goes through LLDB's PDB support, which is weaker than
  the Visual Studio debugger. Calling functions in watches (`Tags.Num()`) fails,
  and arrays and sets with inline allocators are not formatted.
- In `Development` builds the compiler drops some variables entirely, and those
  show as unavailable. Use the `DebugGame` scenario to see them all.
- On Windows, breakpoints and stepping work in your project's code and in the engine
  modules you load symbols for. Frames of other engine modules show names only, and
  those can be the nearest exported function. To load all symbols, copy the debug
  scenario under a label without `UE: ` and delete its `unreal_project_symbols` line.
