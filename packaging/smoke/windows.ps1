# Smoke-tests the Windows packages in -Dist: --version from the portable zip and from an MSI
# install (then uninstalls it), and a GUI launch that must still be running after a few seconds.
#
#   pwsh packaging/smoke/windows.ps1 -Dist dist -Version 0.1.0     (needs an elevated shell for the MSI)
param(
  [Parameter(Mandatory = $true)][string]$Dist,
  [Parameter(Mandatory = $true)][string]$Version
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$want = "vastgrid $Version"
$dist = (Resolve-Path $Dist).Path
$work = Join-Path ([IO.Path]::GetTempPath()) ("vastgrid-smoke-" + [guid]::NewGuid())
New-Item -ItemType Directory -Force -Path $work | Out-Null

function Check([string]$label, [string]$exe) {
  # The release exe is a GUI-subsystem program: pipe its stdout so PowerShell waits and captures it.
  $got = (& $exe --version | Out-String).Trim()
  if ($got -ne $want) { throw "${label}: --version printed '$got', expected '$want'" }
  Write-Host "ok  ${label}: $got"
}

$name = "vastgrid-$Version-x86_64-pc-windows-msvc"
Expand-Archive -Path (Join-Path $dist "$name.zip") -DestinationPath $work
$exe = Join-Path $work "$name\vastgrid.exe"
Check 'zip' $exe

$msi = Join-Path $dist "vastgrid-$Version-x86_64.msi"
$log = Join-Path $work 'install.log'
$p = Start-Process msiexec.exe -ArgumentList @('/i', "`"$msi`"", '/qn', '/l*v', "`"$log`"") -Wait -PassThru
if ($p.ExitCode -ne 0) { Get-Content $log -Tail 50; throw "msiexec /i failed: $($p.ExitCode)" }
$installed = Join-Path $env:ProgramFiles 'vastgrid\vastgrid.exe'
Check 'msi' $installed
$lnk = Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs\vastgrid.lnk'
if (-not (Test-Path $lnk)) { throw "Start menu shortcut missing: $lnk" }
Write-Host "ok  msi: Start menu shortcut present"
$p = Start-Process msiexec.exe -ArgumentList @('/x', "`"$msi`"", '/qn') -Wait -PassThru
if ($p.ExitCode -ne 0) { throw "msiexec /x failed: $($p.ExitCode)" }
if (Test-Path $installed) { throw "uninstall left $installed behind" }
Write-Host "ok  msi: uninstalled cleanly"

# GUI launch with a small CSV: must still be running after 8 s.
$csv = Join-Path $work 'smoke.csv'
"id,name,amount`n1,alpha,3.5`n2,beta,4`n3,`"gamma, delta`",=1+1`n" | Set-Content -NoNewline -Path $csv
$app = Start-Process $exe -ArgumentList "`"$csv`"" -PassThru
Start-Sleep -Seconds 8
if ($app.HasExited) { throw "GUI launch: vastgrid exited with code $($app.ExitCode) before 8 s" }
Stop-Process -Id $app.Id -Force
Write-Host "ok  GUI launch: window stayed up for 8 s with smoke.csv"
Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
