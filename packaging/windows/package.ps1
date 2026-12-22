# Packages a built vastgrid.exe as a portable .zip and an .msi installer.
#
#   pwsh packaging/windows/package.ps1 -Exe target\x86_64-pc-windows-msvc\release\vastgrid.exe -Version 0.1.0 -Out dist
#
# Needs the WiX v5 dotnet tool (`dotnet tool install -g wix --version 5.0.2`).
# Signing: if WINDOWS_SIGN_CERT_PFX (path to a .pfx) and WINDOWS_SIGN_CERT_PASSWORD are set, the exe
# and the msi are signed with signtool and timestamped (see docs/releasing.md); otherwise unsigned.
param(
  [Parameter(Mandatory = $true)][string]$Exe,
  [Parameter(Mandatory = $true)][string]$Version,
  [Parameter(Mandatory = $true)][string]$Out
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$out = (Resolve-Path $Out).Path
$work = Join-Path ([IO.Path]::GetTempPath()) ("vastgrid-pkg-" + [guid]::NewGuid())
$bin = Join-Path $work 'bin'
New-Item -ItemType Directory -Force -Path $bin | Out-Null
Copy-Item $Exe (Join-Path $bin 'vastgrid.exe')

function Sign-File([string]$path) {
  if (-not $env:WINDOWS_SIGN_CERT_PFX) { return }
  $signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" |
    Sort-Object FullName -Descending | Select-Object -First 1
  & $signtool.FullName sign /fd SHA256 /f $env:WINDOWS_SIGN_CERT_PFX /p $env:WINDOWS_SIGN_CERT_PASSWORD `
    /tr http://timestamp.digicert.com /td SHA256 /d vastgrid $path
  if ($LASTEXITCODE -ne 0) { throw "signtool failed on $path" }
}
Sign-File (Join-Path $bin 'vastgrid.exe')

# Portable zip.
$name = "vastgrid-$Version-x86_64-pc-windows-msvc"
$stage = Join-Path $work $name
New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item (Join-Path $bin 'vastgrid.exe') $stage
Copy-Item (Join-Path $root 'README.md'), (Join-Path $root 'CHANGELOG.md') $stage
Copy-Item (Join-Path $root 'LICENSE-MIT') (Join-Path $stage 'LICENSE-MIT.txt')
Copy-Item (Join-Path $root 'LICENSE-APACHE') (Join-Path $stage 'LICENSE-APACHE.txt')
Compress-Archive -Path $stage -DestinationPath (Join-Path $out "$name.zip") -Force

# MSI. The MSI ProductVersion must be numeric: drop any pre-release suffix (0.2.0-rc.1 -> 0.2.0).
$msiVersion = ($Version -split '[-+]')[0]
$msi = Join-Path $out "vastgrid-$Version-x86_64.msi"
wix build (Join-Path $root 'packaging\windows\vastgrid.wxs') -arch x64 `
  -d "Version=$msiVersion" -d "BinDir=$bin" -d "RootDir=$root" -o $msi
if ($LASTEXITCODE -ne 0) { throw "wix build failed" }
Remove-Item -Force -ErrorAction SilentlyContinue ([IO.Path]::ChangeExtension($msi, '.wixpdb'))
Sign-File $msi

Remove-Item -Recurse -Force $work
Get-ChildItem $out | Format-Table Name, Length
