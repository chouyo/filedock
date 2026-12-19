# Build one FileDock Windows installer variant.
# Result: src-tauri/target/release/bundle/nsis/FileDock_<version>_x64-setup-<type>.exe
#
# Usage:
#   .\scripts\build-windows.ps1 -Type skip       # ~3MB, assumes WebView2 is already installed
#   .\scripts\build-windows.ps1 -Type download   # ~3MB, downloads bootstrapper at install time (default config)
#   .\scripts\build-windows.ps1 -Type embed      # ~4MB, embeds bootstrapper, downloads runtime at install time
#   .\scripts\build-windows.ps1 -Type offline    # ~180MB, embeds full WebView2 offline installer
#   .\scripts\build-windows.ps1 -Type fixed -RuntimePath <directory-or-cab>

param(
    [Parameter(Mandatory = $true)]
    [ValidateSet("skip", "download", "embed", "offline", "fixed")]
    [string]$Type,
    [string]$RuntimePath
)

$ErrorActionPreference = "Stop"
function Stop-Build([string]$Message) {
    Write-Host "ERROR: $Message" -ForegroundColor Red
    exit 1
}

$repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$invocationDirectory = (Get-Location).Path
$repoCargoBin = Join-Path $repoRoot "sdk\cargo\bin"
if ($RuntimePath -and -not [System.IO.Path]::IsPathRooted($RuntimePath)) {
    $RuntimePath = Join-Path $invocationDirectory $RuntimePath
}
if (Test-Path (Join-Path $repoCargoBin "cargo.exe")) {
    $env:RUSTUP_HOME = Join-Path $repoRoot "sdk\rustup"
    $env:CARGO_HOME = Join-Path $repoRoot "sdk\cargo"
    if (($env:PATH -split ";") -notcontains $repoCargoBin) {
        $env:PATH = "$repoCargoBin;$env:PATH"
    }
}
Set-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)

# Each build variant applies its WebView2 mode as a config override.
$configs = @{
    skip     = "src-tauri/tauri.conf.skip.json"
    download = "src-tauri/tauri.conf.download.json"
    embed    = "src-tauri/tauri.conf.embed.json"
    offline  = "src-tauri/tauri.conf.offline.json"
    fixed    = "src-tauri/tauri.conf.fixed.json"
}
$config = $configs[$Type]

# Resolve the fixed runtime before starting the frontend or Rust build.
$buildArgs = @("--config", $config)
$runtimeConfigFile = $null
$runtimeTempDir = $null
$runtimeStagedDir = $null
try {
if ($Type -eq "fixed") {
    if (-not $RuntimePath) {
        $RuntimePath = "src-tauri\webview2-runtime"
    }

    $runtimeCab = $null
    if (Test-Path -LiteralPath $RuntimePath -PathType Container) {
        $runtimeExecutables = @(Get-ChildItem -LiteralPath $RuntimePath -Filter "msedgewebview2.exe" -File -Recurse)
        if ($runtimeExecutables.Count -gt 1) {
            Stop-Build "Multiple extracted WebView2 runtimes found under '$RuntimePath'. Pass the desired runtime folder with -RuntimePath."
        }
        if ($runtimeExecutables.Count -eq 0) {
            $runtimeCabs = @(Get-ChildItem -LiteralPath $RuntimePath -Filter "Microsoft.WebView2.FixedVersionRuntime.*.x64.cab" -File)
            if ($runtimeCabs.Count -ne 1) {
                Stop-Build "Expected one x64 Fixed Version CAB in '$RuntimePath'; found $($runtimeCabs.Count). Evergreen installers and x86 CABs cannot be used for this x64 build."
            }
            $runtimeCab = $runtimeCabs[0].FullName
        }
    } elseif (Test-Path -LiteralPath $RuntimePath -PathType Leaf) {
        if ([System.IO.Path]::GetExtension($RuntimePath) -ne ".cab") {
            Stop-Build "Expected a Fixed Version CAB or extracted runtime folder: $RuntimePath"
        }
        $runtimeCab = (Resolve-Path -LiteralPath $RuntimePath).Path
    } else {
        Stop-Build "Fixed WebView2 runtime path not found: $RuntimePath"
    }

    if ($runtimeCab) {
        if ($runtimeCab -match '\.(x86|arm64)\.cab$') {
            Stop-Build "Fixed WebView2 runtime CAB must be x64: $runtimeCab"
        }
    }

    $tauriRoot = (Resolve-Path -LiteralPath "src-tauri").Path
    $stagingName = "filedock-webview2-$([guid]::NewGuid().ToString('N'))"
    $runtimeTempDir = Join-Path $tauriRoot "target\$stagingName"
    New-Item -ItemType Directory -Path $runtimeTempDir | Out-Null

    if ($runtimeCab) {
        Write-Host "Extracting fixed WebView2 runtime: $runtimeCab"
        & expand.exe '-F:*' $runtimeCab $runtimeTempDir | Out-Null
        if ($LASTEXITCODE -ne 0) {
            Stop-Build "Failed to extract fixed WebView2 runtime CAB (exit code $LASTEXITCODE): $runtimeCab"
        }
        $runtimeExecutables = @(Get-ChildItem -LiteralPath $runtimeTempDir -Filter "msedgewebview2.exe" -File -Recurse)
    } else {
        Copy-Item -Path (Join-Path $runtimeExecutables[0].Directory.FullName "*") -Destination $runtimeTempDir -Recurse -Force
        $runtimeExecutables = @(Get-ChildItem -LiteralPath $runtimeTempDir -Filter "msedgewebview2.exe" -File -Recurse)
    }

    if ($runtimeExecutables.Count -ne 1) {
        Stop-Build "Expected exactly one msedgewebview2.exe in '$RuntimePath'; found $($runtimeExecutables.Count)."
    }

    $reader = [System.IO.BinaryReader]::new([System.IO.File]::OpenRead($runtimeExecutables[0].FullName))
    try {
        if ($reader.BaseStream.Length -lt 64 -or $reader.ReadUInt16() -ne 0x5A4D) {
            Stop-Build "Invalid WebView2 executable: $($runtimeExecutables[0].FullName)"
        }
        $reader.BaseStream.Position = 0x3C
        $peOffset = $reader.ReadUInt32()
        if ($peOffset -gt ($reader.BaseStream.Length - 6)) {
            Stop-Build "Invalid WebView2 executable: $($runtimeExecutables[0].FullName)"
        }
        $reader.BaseStream.Position = $peOffset
        if ($reader.ReadUInt32() -ne 0x00004550 -or $reader.ReadUInt16() -ne 0x8664) {
            Stop-Build "Fixed WebView2 runtime must be x64: $($runtimeExecutables[0].FullName)"
        }
    } finally {
        $reader.Dispose()
    }

    $runtimeHash = (Get-FileHash -LiteralPath $runtimeExecutables[0].FullName -Algorithm SHA256).Hash.Substring(0, 16).ToLowerInvariant()
    $stagedPath = Join-Path $tauriRoot "target\filedock-webview2-$runtimeHash"
    if (Test-Path -LiteralPath $stagedPath) {
        Stop-Build "Fixed runtime staging path already exists (another build may be running): $stagedPath"
    }
    Move-Item -LiteralPath $runtimeExecutables[0].Directory.FullName -Destination $stagedPath
    $runtimeStagedDir = $stagedPath
    # Tauri resource paths must be relative: its resource normalizer strips Windows drive letters.
    $runtimeRoot = "target/filedock-webview2-$runtimeHash"
    $runtimeConfig = @{
        bundle = @{
            windows = @{
                webviewInstallMode = @{
                    path = $runtimeRoot
                }
            }
        }
    } | ConvertTo-Json -Compress -Depth 5
    $runtimeConfigFile = Join-Path ([System.IO.Path]::GetTempPath()) "filedock-fixed-$([guid]::NewGuid().ToString('N')).json"
    [System.IO.File]::WriteAllText(
        $runtimeConfigFile,
        $runtimeConfig,
        ([System.Text.UTF8Encoding]::new($false))
    )
    $buildArgs += @("--config", $runtimeConfigFile)
} elseif ($RuntimePath) {
    Write-Host "ERROR: -RuntimePath can only be used with -Type fixed." -ForegroundColor Red
    exit 1
}

Write-Host ""
Write-Host "==================================================" -ForegroundColor Cyan
Write-Host "Building variant: $Type" -ForegroundColor Cyan
Write-Host "==================================================" -ForegroundColor Cyan

& npx tauri build @buildArgs
$buildExitCode = $LASTEXITCODE
} finally {
    if ($runtimeConfigFile -and (Test-Path -LiteralPath $runtimeConfigFile)) {
        Remove-Item -LiteralPath $runtimeConfigFile -Force
    }
    if ($runtimeTempDir -and (Test-Path -LiteralPath $runtimeTempDir)) {
        Remove-Item -LiteralPath $runtimeTempDir -Recurse -Force
    }
    if ($runtimeStagedDir -and (Test-Path -LiteralPath $runtimeStagedDir)) {
        Remove-Item -LiteralPath $runtimeStagedDir -Recurse -Force
    }
}

if ($buildExitCode -ne 0) {
    Write-Host "FAILED: $Type" -ForegroundColor Red
    exit 1
}

# Rename installer with a type suffix so variants don't overwrite each other
$nsisDir = "src-tauri/target/release/bundle/nsis"
$baseExe = Get-ChildItem -Path $nsisDir -Filter "FileDock_*_x64-setup.exe" -ErrorAction SilentlyContinue |
           Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $baseExe) {
    Write-Host "Build succeeded but no installer found in $nsisDir" -ForegroundColor Red
    exit 1
}
$version  = ([regex]::Match($baseExe.Name, 'FileDock_(.+?)_x64-setup\.exe')).Groups[1].Value
$destFile = Join-Path $nsisDir ("FileDock_${version}_x64-setup-${Type}.exe")
Move-Item -LiteralPath $baseExe.FullName -Destination $destFile -Force
$sizeMB = [math]::Round((Get-Item -LiteralPath $destFile).Length / 1MB, 1)
Write-Host "OK: $Type -> $destFile ($sizeMB MB)" -ForegroundColor Green
exit 0
