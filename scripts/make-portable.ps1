# Pack the Windows client, pinned core and optional service installer into a portable ZIP.
param([Parameter(Mandatory = $true)][string]$Tag, [switch]$PackageOnly)
$ErrorActionPreference = 'Stop'
$version = $Tag.TrimStart('v')
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw 'Expected a release version' }
$release = (Resolve-Path (Join-Path $PSScriptRoot '../src-tauri/target/release')).Path
$out = if ($PackageOnly) { Join-Path $release 'bundle/portable' } else { $env:RUNNER_TEMP }
[IO.Directory]::CreateDirectory($out) | Out-Null
$zip = Join-Path $out "ShredingerBox_${version}_x64-portable.zip"
$temp = Join-Path $out ([guid]::NewGuid().ToString() + '.zip')
Add-Type -AssemblyName System.IO.Compression.FileSystem
try {
    $archive = [IO.Compression.ZipFile]::Open($temp, 'Create')
    try {
        foreach ($name in 'ShredingerBox.exe', 'sing-box.exe', 'ShredingerBox-TUN.msi') {
            [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, (Join-Path $release $name), "ShredingerBox/$name") | Out-Null
        }
        $writer = [IO.StreamWriter]::new($archive.CreateEntry('ShredingerBox/portable.txt').Open())
        try {
            $writer.WriteLine("ShredingerBox $version - portable")
            $writer.WriteLine("Настройки, подписки и статистика находятся в папке data рядом с программой.")
            $writer.WriteLine("Для TUN без повторных запросов открой Настройки и нажми «Установить службу».")
            $writer.WriteLine("Для обновления распакуй новый архив поверх старой папки, сохранив data.")
        } finally { $writer.Dispose() }
    } finally { $archive.Dispose() }
    if ([IO.File]::Exists($zip)) { [IO.File]::Replace($temp, $zip, [NullString]::Value) }
    else { [IO.File]::Move($temp, $zip) }
} finally {
    if ([IO.File]::Exists($temp)) { [IO.File]::Delete($temp) }
}
if (!$PackageOnly) {
    gh release upload $Tag $zip --clobber
    if ($LASTEXITCODE -ne 0) { throw 'Portable ZIP upload failed' }
}
Write-Host $zip
