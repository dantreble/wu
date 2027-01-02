# Working on Unreal support

What to know before changing this code. [The extension's README](../../extensions/unreal/README.md)
covers using it.

## Where things are

| Part | Path |
| --- | --- |
| Helper: engine discovery, compile database, tasks, debug scenarios, specifier server | `tooling/wu-unreal/src` |
| LLDB script: symbol loading, corrected PDBs, variable summaries | `tooling/wu-unreal/src/unreal_debugger.py`, embedded in the helper |
| Reading assets | `tooling/wu-unreal/src/asset.rs` |
| Shader navigation: language server; reading HLSL as C++, includes, links to C++ | `shader_server.rs`, `code_index/shaders.rs` in `tooling/wu-unreal/src` |
| Blueprint usages: search and cache, C++ symbols, results | `blueprint_files.rs`, `cpp_symbols.rs`, `blueprint_results.rs` in `tooling/wu-unreal/src` |
| Redirects for renamed properties | `property_redirects.rs` in `tooling/wu-unreal/src`, offered by `offer_property_redirect` in `crates/editor/src/lsp_ext.rs` |
| Opening a usage from Wu's results | `open_blueprint_usage` in `crates/editor/src/lsp_ext.rs`, then `WuBlueprintOpener.cpp` in the plugin |
| Names for "Replace with deduced type" | `clangd_proxy/deduced_type.rs`, `scope_of_type` in `code_index/resolver.rs` |
| Naming conventions: clang-tidy's rules, booleans, names for extracted variables | `naming.rs`, `clangd_proxy/tweaks.rs` in `tooling/wu-unreal/src`; redirect after the quick fix in `renamed_by_action`, `crates/editor/src/lsp_ext.rs` |
| New Unreal Class dialog; its files and class list come from the helper's `new-class` command | `crates/unreal_ui`, `tooling/wu-unreal/src/new_class.rs` |
| Unreal Editor plugin, embedded in the helper | `tooling/wu-unreal/unreal-plugin` |
| Our own clangd: patches, building, what to ship | `tooling/clangd` |
| Headers that it prepares for all files | `tooling/wu-unreal/src/shared_pch.rs` |
| Extension | `extensions/unreal` |
| Zip for PCs without Rust | `script/package-unreal.ps1`, `tooling/wu-unreal/package` |
| Installer, made from the zip's folder | `script/build-unreal-installer.ps1`, `tooling/wu-unreal/installer` |
| `language_servers_for_folders` setting | `crates/project/src/lsp_store.rs` |
| Solution view in the file tree | `crates/project_panel/src/solution_view.rs`, `update_solution_views` in `project_panel.rs`; `write_solution_view` in `tooling/wu-unreal/src/setup.rs` |
| Folders read as they are opened | `open_folder_on_demand` in `crates/project/src/worktree_store.rs` |
| Arrow at the debugger's current line | `crates/editor/src/element.rs`, `layout_debug_line_arrow` |
| Coming forward on a stop | `crates/debugger_ui/src/session/running.rs`, `activate` in `crates/gpui_windows/src/window.rs` |
| `wu --save-all` | `crates/cli/src/main.rs`, `save_edited_files` in `crates/wu/src/wu/open_listener.rs` |
| Run buttons on automation tests | tags in `crates/grammars/src/cpp/runnables.scm`, tasks in `automation_test_tasks`, debug locator in the extension |

## Building on Windows

Needs Rust through rustup, CMake on `PATH`, and the Visual Studio 2022 C++ build
tools with a Windows SDK and the Spectre-mitigated libraries. A
release build of Wu took 20 to 40 minutes on a 20-thread PC.

```powershell
cargo build --release -p wu -p cli
cargo install --path tooling/wu-unreal
```

`wu-unreal open` starts the `wu` beside it, then the one on `PATH`. To use the one
you built, set `WU_CLI` to `target\release\cli.exe`.

Install the extension with `wu: install dev extension`. If compiling it fails
inside this workspace, copy `extensions/unreal` to a folder outside it first.

## Checking a change

```powershell
cd tooling/wu-unreal
cargo test
cargo clippy --all-targets -- --deny warnings
cargo fmt --check
```

In `debugger_ui`, `test_escape_code_processing`,
`test_invert_axis_on_panel_position_change` and
`test_save_debug_scenario_to_file` failed on Windows for reasons unrelated to
this work.

## Traps

- **New files in `assets/` need a rebuild of the `assets` crate.** Cargo does not
  notice them, so touch `crates/assets/src/assets.rs`. Otherwise the icon is
  missing and Wu only logs an error.
- **Building an Unreal project rewrites its response files** with paths under
  `Z:\UEVFS`, a drive that exists only during the build. The project, engine,
  compiler and Windows SDK are all affected. clangd reads our copies in
  `.wu/compile-database/project` instead, also of the `Definitions.h` they name.
- **`GenerateClangDatabase` always passes `-NoPCH`.** `add_precompiled_headers`
  repeats UnrealBuildTool's choice of header from `modules.json`, and uses the
  header's source because the wrappers exist only after a build.
- **clangd shows no errors for a file whose precompiled header fails to load.** After
  changing the patches in `tooling/clangd`, open a file with a mistake in it while the
  prepared header is missing, cut short and out of date.
- **A killed clangd leaves over 100 MB per open file in the temporary folder.** Scripts
  should send `shutdown` and `exit`. `clangd_proxy/temporary_files.rs` cleans up after
  the clangd it starts.
- **Some engine modules do not compile merged.** clangd's log then says
  `Failed to compile ...Module.<Name>...`. If each file compiles alone, add the module
  to `UNMERGED_MODULES` in `engine_database.rs`. `CQTest` is the only one among the
  modules Lyra uses in 5.9.
- **Bump the scope marker** in `update_compile_database` when the database's
  contents change, or existing projects keep the old one.
- **Test the debugger with a real window.** With `-nullrhi` no shaders compile, so
  the stall from NVIDIA's JIT hook does not show.
- **Summaries must read memory.** Expressions that call functions fail with PDBs.
- **LLDB cannot read locals held in half of an XMM register**, and MSVC describes
  parameters twice in optimized code. That is why the script corrects a copy of
  the PDB. LLDB's scripted frame providers were tried first and crashed.
- **DebugGame has its own editor executable** in Unreal Engine 5,
  `UnrealEditor-Win64-DebugGame.exe`. The Development one ignores `-debug` and loads the
  project's Development modules. The engine's modules are listed in
  `UnrealEditor.modules` for both.
- **clangd shows 0% for a couple of minutes** on opening a project it has already
  indexed. It is loading the saved index, not starting again.
- **Changing what the scanner finds needs a new `MAGIC`** in
  `src/code_index/store.rs`, or saved indexes keep the old answers.
- **wu merges the answers of all language servers**, so the index answers through
  `wu-unreal clangd`, which sits between wu and clangd, instead of as a second
  server that would list everything twice.
- **clangd without its index knows no headers to include.** `missing_includes.rs`
  adds them to clangd's completions and code actions. Completion runs on every
  key press, so it reads the index without first updating it.
- **wu runs a code action's edit or its command, never both.** The fix that adds a
  module is a command: `clangd_proxy.rs` writes `Build.cs` to disk, then asks wu to
  add the include. Editing `Build.cs` through wu would leave it unsaved, and no
  language server is told what unsaved C# files hold.
- **clang-tidy can only require `b` for booleans together with Hungarian prefixes for
  every other type**, so `naming.rs` finds them in the text, and `clangd_proxy.rs` adds
  them to clangd's diagnostics for the same version of the file.
- **clang-tidy anchors `IgnoredRegexp` without brackets**: `a|b` needs its own, or it
  accepts anything that ends in `b`.
- **clangd rereads its compile database at most every 5 seconds**, so a refresh
  waits that long before telling clangd to compile the open files again.
- **`GenerateClangDatabase` overwrites the normal build's files** in an installed
  engine, and the next build then compiles everything: 388 steps instead of 6 in a
  game on 5.7. `build_files.rs` puts them back. For a class that was added, a refresh
  only runs `-Mode=UnrealHeaderTool`, and clangd borrows the compile command of a file
  nearby.
- **clangd does not notice a missing header that appears later.** It looks again when
  any open file is saved, so a refresh ends by sending it a `didSave`.
- **Windows cannot replace a mapped file.** Each saved index gets a new name, and
  older ones are deleted once nothing has them open.
- **tree-sitter was tried for the index.** It ran at 7 MB/s and failed to parse
  61 of 77 engine files, because it does not know Unreal's macros.
- **Live Coding never calls `SaveAllOpenDocuments`**, and has no delegate for the
  start of a compile. The plugin instead waits inside the log line "Starting Live
  Coding compile.", which the engine writes on the thread the compiler is waiting
  for. Read from the 5.9 source; if an engine changes that text, the save stops
  happening without an error.
- **With several development builds of Wu open, only the first answers the CLI**, so
  Live Coding saves only that one's files.
- **A debug build reads its language files from the folder it is started in.** Started
  in a checkout of an older branch, it shows no run buttons on automation tests.
- **Some breakpoints never stop in Development builds**, because the code is
  optimised. One on a function's only `UE_LOG` line moved to a closing brace that the
  code skips; one on the opening brace worked.
- **Release tags must not start with `v`**, which starts the release workflow.

- **Raise `CACHE_VERSION`** in `blueprint_files.rs` when `asset.rs` reads something
  new, or projects keep the old entries.
- **A new Unreal version can change the asset format.** Compare
  `EUnrealEngineObjectUE5Version` and the files named at the top of `asset.rs`,
  then raise `NEWEST_UE5_VERSION`. Until then its assets are reported as unreadable.
- **Do not commit Epic's assets as test data.** Their license forbids it; the
  tests in `asset.rs` write their own.

## Open problems

- **Indexing the engine for the first time is slow.** The index is not shared
  between projects or PCs. `--index project` skips engine `.cpp` files.
  This only affects projects on clangd's index (`--indexer clangd`).
- **Not tried yet:** coming forward again after Windows refuses once.
- **Tested, but not through Wu's own window:** both debug scenarios,
  `unreal_engine_symbols`, `engine-modules.txt` and stepping into the engine and back
  out, with CodeLLDB 1.12.3 and a source build of Unreal 5.9. Skipping containers on
  Step Into was tried on one call only.
- **Step Into can still stop in an inlined function** that `STEP_OVER` in the debugger
  script does not cover. Its caller's locals are then one frame up, and leaving the
  engine function takes one more step out.
- **LLDB sometimes lists the project's module twice.** Breakpoints and memory use were
  unaffected; the cause is unknown.
- **Behind upstream:** this branch is based on Wu 1.7.0.
- The extension's README lists the limits that need changes to Wu.
