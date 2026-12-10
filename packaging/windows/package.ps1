param(
    [string]$OutDir = "dist\windows-x86_64"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")
Set-Location $RepoRoot

Write-Host "[*] Building release binaries (mxdpi, mxdpi-tray)..."
cargo build --release --bin mxdpi --bin mxdpi-tray

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
Copy-Item "target\release\mxdpi.exe" -Destination $OutDir -Force
Copy-Item "target\release\mxdpi-tray.exe" -Destination $OutDir -Force
Copy-Item "README.md" -Destination $OutDir -Force

$ChecksumFile = Join-Path $OutDir "SHA256SUMS.txt"
Get-ChildItem -Path $OutDir -File | Where-Object { $_.Name -ne "SHA256SUMS.txt" } | ForEach-Object {
    $hash = (Get-FileHash -Algorithm SHA256 -Path $_.FullName).Hash.ToLowerInvariant()
    "$hash  $($_.Name)"
} | Set-Content -Path $ChecksumFile -Encoding ASCII

Write-Host "[OK] Packaged Windows release in $OutDir"
