# Working on Unreal support

What to know before changing this code. [The extension's README](../../extensions/unreal/README.md)
covers using it.

## Where things are

| Part | Path |
| --- | --- |
| Helper: engine discovery, compile database, tasks, debug scenarios, specifier server | `tooling/wu-unreal/src` |
| LLDB script: symbol loading, corrected PDBs, variable summaries | `tooling/wu-unreal/src/unreal_debugger.py`, embedded in the helper |
| Unreal Editor plugin, embedded in the helper | `tooling/wu-unreal/unreal-plugin` |
| Extension | `extensions/unreal` |
| Zip for PCs without Rust | `script/package-unreal.ps1`, `tooling/wu-unreal/package` |
| `language_servers_for_folders` setting | `crates/project/src/lsp_store.rs` |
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
  `.wu/compile-database/project` instead.
- **Bump the scope marker** in `update_compile_database` when the database's
  contents change, or existing projects keep the old one.
- **Test the debugger with a real window.** With `-nullrhi` no shaders compile, so
  the stall from NVIDIA's JIT hook does not show.
- **Summaries must read memory.** Expressions that call functions fail with PDBs.
- **LLDB cannot read locals held in half of an XMM register**, and MSVC describes
  parameters twice in optimized code. That is why the script corrects a copy of
  the PDB. LLDB's scripted frame providers were tried first and crashed.
- **clangd shows 0% for a couple of minutes** on opening a project it has already
  indexed. It is loading the saved index, not starting again.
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

## Open problems

- **Indexing the engine for the first time is slow.** The index is not shared
  between projects or PCs. `--index project` skips engine `.cpp` files.
- **Not tried yet:** the `DebugGame` scenario, and a source build of the engine
  with the current debugger script. Also coming forward again after Windows refuses
  once.
- **Behind upstream:** this branch is based on Wu 1.7.0.
- The extension's README lists the limits that need changes to Wu.
