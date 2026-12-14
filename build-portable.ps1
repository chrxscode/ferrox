# Baut CBS Explorer im Release-Modus und packt die Portable-Version.
# Ergebnis: dist\CBSexplorer-portable-<version>.zip
#
# Aufruf:  powershell -ExecutionPolicy Bypass -File .\build-portable.ps1

$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
Write-Host "Baue CBS Explorer $version (Release, statische C-Runtime) ..."
cargo build --release
if ($LASTEXITCODE -ne 0) { throw "Build fehlgeschlagen" }

$name = "CBSexplorer-portable-$version"
$out = Join-Path "dist" $name
if (Test-Path $out) { Remove-Item $out -Recurse -Force }
New-Item -ItemType Directory -Force $out | Out-Null

Copy-Item "target\release\CBSexplorer.exe" $out
Copy-Item "README.md" $out
@"
Diese Datei schaltet den Portable-Modus ein.
Einstellungen werden im Unterordner "data" neben CBSexplorer.exe gespeichert.
Datei loeschen = Einstellungen wieder unter %APPDATA% ablegen.
"@ | Set-Content -Encoding UTF8 (Join-Path $out "portable.txt")

$zip = Join-Path "dist" "$name.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path "$out\*" -DestinationPath $zip
$size = [math]::Round((Get-Item "$out\CBSexplorer.exe").Length / 1MB, 1)
Write-Host "Fertig: $zip  (EXE: $size MB)"
