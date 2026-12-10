param(
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Push-Location $repoRoot
try {
    # Read app version from crates/gpui-app/Cargo.toml.
    $cargoToml = Get-Content -Path (Join-Path $repoRoot "crates\gpui-app\Cargo.toml") -Raw
    if ($cargoToml -notmatch '(?m)^version\s*=\s*"([^"]+)"') {
        throw "Could not read version from crates\gpui-app\Cargo.toml"
    }
    $version = $Matches[1]
    $parts = $version.Split('.')
    $major = if ($parts.Length -ge 1) { $parts[0] } else { "0" }
    $minor = if ($parts.Length -ge 2) { $parts[1] } else { "0" }
    $patch = if ($parts.Length -ge 3) { $parts[2] } else { "0" }
    $versionQuad = "$major.$minor.$patch.0"

    if (-not $SkipBuild) {
        Write-Host "Building release binary (v$version)..."
        & cargo build --release --locked
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release --locked failed with exit code $LASTEXITCODE"
        }
    }

    $releaseDir = Join-Path $repoRoot "target\release"
    $builtExe = Join-Path $releaseDir "nexory-gpui.exe"
    $namedExe = Join-Path $releaseDir "Nexory Clipping.exe"
    if (-not (Test-Path $builtExe)) {
        throw "Release binary not found at $builtExe"
    }

    $needsStage = -not (Test-Path $namedExe) -or ((Get-FileHash $builtExe -Algorithm SHA256).Hash -ne (Get-FileHash $namedExe -Algorithm SHA256).Hash)
    if ($needsStage) {
        Copy-Item -Path $builtExe -Destination $namedExe -Force
    }
    Write-Host "Staged release executable: $namedExe"

    # Locate Inno Setup compiler (ISCC.exe).
    $iscc = $null
    $cmd = Get-Command ISCC.exe -ErrorAction SilentlyContinue
    if ($cmd) {
        $iscc = $cmd.Source
    }
    if (-not $iscc) {
        $candidates = @(
            "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
            "C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
            "C:\Program Files\Inno Setup 6\ISCC.exe"
        )
        foreach ($candidate in $candidates) {
            if (Test-Path $candidate) {
                $iscc = $candidate
                break
            }
        }
    }
    if (-not $iscc) {
        throw "ISCC.exe not found. Install Inno Setup 6 (winget install JRSoftware.InnoSetup)."
    }

    $setupName = "Nexory-Clipping-$version-x64-setup.exe"
    $setupOut = Join-Path $releaseDir $setupName
    $issScript = Join-Path $PSScriptRoot "nexory-clipping.iss"

    Write-Host "Building Inno Setup installer with $iscc..."
    & $iscc `
        "/DAppVersion=$version" `
        "/DAppVersionQuad=$versionQuad" `
        "/DExeSource=$namedExe" `
        "/DOutputDir=$releaseDir" `
        $issScript
    if ($LASTEXITCODE -ne 0) {
        throw "ISCC.exe failed with exit code $LASTEXITCODE"
    }

    $exeItem = Get-Item $namedExe
    $setupItem = Get-Item $setupOut
    $exeHash = (Get-FileHash $namedExe -Algorithm SHA256).Hash.ToLower()
    $setupHash = (Get-FileHash $setupOut -Algorithm SHA256).Hash.ToLower()

    Write-Host ""
    Write-Host "Build complete:"
    Write-Host ("  App exe   : {0} ({1:N2} MiB)  SHA-256: {2}" -f $exeItem.FullName, ($exeItem.Length / 1MB), $exeHash)
    Write-Host ("  Installer : {0} ({1:N2} MiB)  SHA-256: {2}" -f $setupItem.FullName, ($setupItem.Length / 1MB), $setupHash)
} finally {
    Pop-Location
}
