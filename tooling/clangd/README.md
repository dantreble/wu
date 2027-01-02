# wu's clangd

clangd 23.1.0 with two patches that make Unreal projects load faster and use less
memory. `wu-unreal` prefers it when it is in a `clangd` folder next to the program,
and works with the official clangd when it is not.

On a UE 5.7 game with six files open:

| | Official clangd | This clangd |
| --- | --- | --- |
| All six files loaded | 58 to 66 s | 16 to 18 s |
| Memory once loaded | 750 to 810 MB | 440 to 470 MB |
| Memory after adding an `#include` | about 1,180 MB | about 400 MB |
| Highest memory while loading | about 9 GB | 2.7 GB |

## The patches

**`shared-pch.patch`** lets files use a precompiled header that clangd prepared. The
official clangd ignores precompiled headers, so it parses Unreal's shared header again
for every file. `wu-unreal setup` prepares the header with
`clangd --check=<header> --check-build-pch=<output>`, and
`tooling/wu-unreal/src/shared_pch.rs` decides which files share one.

A file whose precompiled header cannot be loaded shows no errors at all, which looks
like a file without mistakes. So this clangd:

- parses the headers normally when the prepared one is missing, cut short, from another
  clangd or older than a header in it. It checks at most every 10 seconds.
- does the same when its own temporary file for an open file is lost, for example on a
  full disk.
- shows an error when it cannot parse a file at all.

It cannot detect damage inside a prepared header and crashes on it, so setup compares
a checksum and prepares a damaged one again.

**`windows-memory.patch`** selects Windows' segment heap in clangd's manifest. The
default heap keeps hundreds of MB that clangd has freed. It also stops Windows from
committing the whole stack of every thread.

## Building

Needs the Visual Studio C++ build tools, CMake and Ninja. Both patches are against
llvm-project `ea7d852a70e8bdfaf601d6626a760f9771b2c4b4`. In an
"x64 Native Tools Command Prompt", with `<wu>` as this repository:

```bat
git -C llvm-project apply <wu>\tooling\clangd\shared-pch.patch
git -C llvm-project apply <wu>\tooling\clangd\windows-memory.patch
cmake -G Ninja -S llvm-project/llvm -B build -DCMAKE_BUILD_TYPE=Release ^
  "-DLLVM_ENABLE_PROJECTS=clang;clang-tools-extra" -DLLVM_TARGETS_TO_BUILD=X86 ^
  -DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded ^
  -DLLVM_INCLUDE_TESTS=OFF -DCLANG_INCLUDE_TESTS=OFF ^
  -DLLVM_INCLUDE_EXAMPLES=OFF -DLLVM_INCLUDE_BENCHMARKS=OFF -DLLVM_INCLUDE_DOCS=OFF ^
  -DLLVM_ENABLE_ZLIB=OFF -DLLVM_ENABLE_ZSTD=OFF -DLLVM_ENABLE_LIBXML2=OFF ^
  -DLLVM_ENABLE_DIA_SDK=OFF -DLLVM_PARALLEL_LINK_JOBS=1
ninja -C build clangd
```

A full build took 61 minutes with 4 compile jobs on a 6-core PC. `MultiThreaded` links the C++ runtime
in, so that clangd starts on PCs without Microsoft's redistributable. The DIA SDK is off
because it needs the optional ATL component.

## What to ship

```
bin\wu-unreal.exe
bin\clangd\bin\clangd.exe                  from build\bin, 46 MB
bin\clangd\lib\clang\23\include\           from build\lib\clang\23\include, 8 MB
bin\clangd\LICENSE.TXT                     from llvm-project\llvm
```

`script/package-unreal.ps1 -ClangdDir <folder>` adds such a `clangd` folder to the
package. Do not ship prepared headers: each works only with the clangd that made it
and holds paths of that PC, so setup makes them on each PC.
