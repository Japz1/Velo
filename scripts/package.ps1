$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root

$cargoBin = if ($env:CARGO_HOME) { Join-Path $env:CARGO_HOME "bin" } else { "D:\.cargo\bin" }
$env:Path = "$cargoBin;$env:USERPROFILE\.cargo\bin;$env:Path"
cargo build --release -p player-app

$dist = Join-Path $root "dist\Velo"
if (Test-Path $dist) { Remove-Item $dist -Recurse -Force }
New-Item -ItemType Directory -Force $dist | Out-Null

Copy-Item (Join-Path $root "target\release\Velo.exe") $dist -Force
Copy-Item (Join-Path $root "config.default.toml") (Join-Path $dist "config.toml") -Force

$ffmpegBin = Resolve-Path (Join-Path $root "..\deps\ffmpeg\bin")
# Only bundle FFmpeg DLLs actually linked by Velo.exe (skips unused avfilter & avdevice).
$neededDlls = @("avcodec-62.dll", "avformat-62.dll", "avutil-60.dll", "swresample-6.dll", "swscale-9.dll")
foreach ($dll in $neededDlls) {
    $src = Join-Path $ffmpegBin $dll
    if (Test-Path $src) {
        Copy-Item $src $dist -Force
    }
}

$zip = Join-Path $root "dist\Velo-win64.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path "$dist\*" -DestinationPath $zip
Write-Host "Packaged portable build at $zip"

$iscc = Join-Path $root "..\deps\innosetup\ISCC.exe"
$iss = Join-Path $root "installer\rust-win11-player.iss"
if ((Test-Path $iscc) -and (Test-Path $iss)) {
    & $iscc $iss
    Write-Host "Built Windows installer at $(Join-Path $root 'dist\Velo-setup-win64.exe')"
}
Pop-Location
