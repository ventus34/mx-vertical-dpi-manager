param(
    [string]$OutDir = "dist\windows-x86_64",
    [string]$Target = ""
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")
Set-Location $RepoRoot

if ($Target) {
    Write-Host "[*] Building release binaries (mxdpi, mxdpi-tray) for $Target..."
    cargo build --release --target $Target --bin mxdpi --bin mxdpi-tray
    $BinDir = "target\$Target\release"
} else {
    Write-Host "[*] Building release binaries (mxdpi, mxdpi-tray)..."
    cargo build --release --bin mxdpi --bin mxdpi-tray
    $BinDir = "target\release"
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
Copy-Item "$BinDir\mxdpi.exe" -Destination $OutDir -Force
Copy-Item "$BinDir\mxdpi-tray.exe" -Destination $OutDir -Force
Copy-Item "README.md" -Destination $OutDir -Force

$ChecksumFile = Join-Path $OutDir "SHA256SUMS.txt"
Get-ChildItem -Path $OutDir -File | Where-Object { $_.Name -ne "SHA256SUMS.txt" } | ForEach-Object {
    $hash = (Get-FileHash -Algorithm SHA256 -Path $_.FullName).Hash.ToLowerInvariant()
    "$hash  $($_.Name)"
} | Set-Content -Path $ChecksumFile -Encoding ASCII

Write-Host "[OK] Packaged Windows release in $OutDir"
