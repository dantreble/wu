# Makes a Windows installer from the folder that script/package-unreal.ps1 made.
# Needs Inno Setup 6: winget install JRSoftware.InnoSetup
param(
    [Parameter(Mandatory)][string]$PackageDir,
    [Parameter(Mandatory)][string]$OutputDir,
    # For a copy of Inno Setup outside the usual folders.
    [string]$InnoSetupDir
)
$ErrorActionPreference = "Stop"

$helper = (Resolve-Path "$PSScriptRoot\..\tooling\wu-unreal").Path
$package = (Resolve-Path $PackageDir).Path
New-Item -ItemType Directory -Force $OutputDir | Out-Null
$output = (Resolve-Path $OutputDir).Path

foreach ($file in "Wu.exe", "bin\wu.exe", "bin\wu-unreal.exe", "bin\clangd\bin\clangd.exe", "extension\extension.wasm") {
    if (-not (Test-Path (Join-Path $package $file))) {
        throw "$package has no $file"
    }
}

$version = (Select-String -Path "$helper\Cargo.toml" -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches.Groups[1].Value

$compiler = @(
    if ($InnoSetupDir) { "$InnoSetupDir\ISCC.exe" }
    "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe"
    "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
    "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $compiler) {
    throw "Inno Setup 6 is not installed. Run: winget install JRSoftware.InnoSetup"
}

& $compiler /Qp "/DPackageDir=$package" "/DOutputDir=$output" "/DVersion=$version" "$helper\installer\wu-unreal.iss"
if ($LASTEXITCODE -ne 0) {
    throw "Inno Setup failed with exit code $LASTEXITCODE"
}
Get-Item "$output\wu-unreal-setup-x86_64.exe" | Select-Object FullName, Length
