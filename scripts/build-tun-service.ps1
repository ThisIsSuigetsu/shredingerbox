# Package the optional machine-wide network service from the completed Windows release.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
Push-Location $root
$previousTarget = $env:CARGO_TARGET_DIR
try {
    $releaseDir = (Resolve-Path 'src-tauri/target/release').Path
    $version = (Get-Content -Raw package.json | ConvertFrom-Json).version
    if ((Get-Item (Join-Path $releaseDir 'shredingerbox.exe')).VersionInfo.ProductVersion -ne $version) {
        throw "Build ShredingerBox $version before packaging its service"
    }
    # Tauri stamps the bundle type into the executable. Work on a separate copy
    # so that building the service does not change the portable client.
    $env:CARGO_TARGET_DIR = Join-Path (Split-Path $releaseDir) 'tun-service-msi'
    $stage = Join-Path $env:CARGO_TARGET_DIR 'release'
    [IO.Directory]::CreateDirectory($stage) | Out-Null
    foreach ($name in 'shredingerbox.exe', 'sing-box.exe') {
        Copy-Item -LiteralPath (Join-Path $releaseDir $name) -Destination $stage -Force
    }
    $digest = (Get-FileHash -LiteralPath (Join-Path $stage 'sing-box.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText((Join-Path $stage 'tun-core.wxi'), "<Include><?define CoreDigest=`"$digest`" ?></Include>")
    & npm.cmd run tauri bundle -- --bundles msi --config src-tauri/tauri.tun-service.conf.json
    if ($LASTEXITCODE -ne 0) { throw 'TUN service packaging failed' }
    $msi = Join-Path $stage "bundle/msi/ShredingerBox_${version}_x64_en-US.msi"
    Copy-Item -LiteralPath $msi -Destination (Join-Path $releaseDir 'ShredingerBox-TUN.msi') -Force
} finally {
    $env:CARGO_TARGET_DIR = $previousTarget
    Pop-Location
}
