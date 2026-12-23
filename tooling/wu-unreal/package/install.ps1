# Sets up the unzipped package for the current user: installs the prebuilt
# extension, and puts `wu` and `wu-unreal` on PATH. -Uninstall undoes both.
param(
    [string]$DataDir = (Join-Path $env:LOCALAPPDATA "Wu"),
    [switch]$NoPath,
    [switch]$Uninstall
)
$ErrorActionPreference = "Stop"

$package = Split-Path -Parent $MyInvocation.MyCommand.Path
$programs = Join-Path $package "bin"
$extension = Join-Path $DataDir "extensions\installed\unreal"

if (Test-Path $extension) {
    $item = Get-Item $extension -Force
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        # A dev extension: remove the link, not the folder it points to.
        $item.Delete()
    } else {
        Remove-Item $extension -Recurse -Force
    }
}

if (-not $Uninstall) {
    # Windows blocks programs from a downloaded zip until they are unblocked.
    Get-ChildItem $package -Recurse -File | Unblock-File
    New-Item -ItemType Directory -Force (Split-Path -Parent $extension) | Out-Null
    Copy-Item (Join-Path $package "extension") $extension -Recurse
    Write-Host "Installed the Unreal extension in $extension"
}

if (-not $NoPath) {
    # Read and written unexpanded, so entries like %USERPROFILE%\bin survive.
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
    $path = [string]$key.GetValue("Path", "", "DoNotExpandEnvironmentNames")
    $entries = @($path -split ";" | Where-Object { $_ -and $_.TrimEnd("\") -ne $programs })
    if (-not $Uninstall) {
        $entries = @($programs) + $entries
    }
    $key.SetValue("Path", ($entries -join ";"), "ExpandString")
    $key.Close()
    # Tells running programs, Explorer among them, that the environment changed.
    [Environment]::SetEnvironmentVariable("WuUnrealInstall", $null, "User")
    Write-Host "Updated PATH; open a new terminal to use it"
}

if ($Uninstall) {
    Write-Host "Uninstalled. You can delete this folder now."
} else {
    Write-Host 'Open a project with: wu-unreal open C:\path\to\Game.uproject'
}
