# Zips a release build of Wu with the wu-unreal helper and the prebuilt Unreal
# extension, for PCs without a Rust toolchain. Build these first:
#   cargo build --release -p wu -p cli
#   cargo build --release --manifest-path tooling/wu-unreal/Cargo.toml
param(
    [Parameter(Mandatory)][string]$TargetDir,
    [Parameter(Mandatory)][string]$HelperTargetDir,
    # Built by `wu: install dev extension` or the extension_cli crate.
    [Parameter(Mandatory)][string]$ExtensionWasm,
    [Parameter(Mandatory)][string]$OutputDir,
    # The `bin`, `lib` and license of our own clangd, see tooling/clangd/README.md.
    # Without it Wu downloads the official one, which loads files more slowly.
    [string]$ClangdDir
)
$ErrorActionPreference = "Stop"

$workspace = (Resolve-Path "$PSScriptRoot\..").Path
$name = "wu-unreal-windows-x86_64"
$package = Join-Path $OutputDir $name
if (Test-Path $package) {
    Remove-Item $package -Recurse -Force
}
foreach ($folder in "bin", "x64", "extension") {
    New-Item -ItemType Directory -Force (Join-Path $package $folder) | Out-Null
}

Copy-Item "$TargetDir\release\wu.exe" "$package\Wu.exe"
Copy-Item "$TargetDir\release\conpty.dll" $package
Copy-Item "$TargetDir\release\OpenConsole.exe" "$package\x64"
Copy-Item "$TargetDir\release\cli.exe" "$package\bin\wu.exe"
Copy-Item "$HelperTargetDir\release\wu-unreal.exe" "$package\bin"
if ($ClangdDir) {
    Copy-Item $ClangdDir "$package\bin\clangd" -Recurse
}

$extension = "$workspace\extensions\unreal"
Copy-Item "$extension\extension.toml", "$extension\README.md" "$package\extension"
Copy-Item "$extension\snippets", "$extension\schemas" "$package\extension" -Recurse
Copy-Item $ExtensionWasm "$package\extension\extension.wasm"

Copy-Item "$workspace\tooling\wu-unreal\package\*" $package
Copy-Item "$workspace\LICENSE-GPL", "$workspace\LICENSE-APACHE" $package
$commit = git -C $workspace rev-parse HEAD
$repository = (git -C $workspace remote get-url origin) -replace "\.git$", ""
"Source code: $repository/tree/$commit" | Set-Content "$package\SOURCE.txt" -Encoding ascii

$archive = "$package.zip"
if (Test-Path $archive) {
    Remove-Item $archive
}
Compress-Archive $package $archive
Get-Item $archive | Select-Object FullName, Length
