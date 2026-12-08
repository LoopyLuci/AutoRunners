# Build AutoRunners and (re)install the service + CLI for this user. Running slots are restarted
# (idle ones just re-register; a running job would be killed and auto re-run, so pause first if busy).
param([int]$Jobs = 8, [switch]$NoBuild)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$dst = Join-Path $env:LOCALAPPDATA 'Programs\AutoRunners'
Set-Location $root
if (-not $NoBuild) { cargo build --release -j $Jobs; if ($LASTEXITCODE) { throw "build failed" } }
New-Item -ItemType Directory $dst -Force | Out-Null
$p = Get-Process autorunnersd -ErrorAction SilentlyContinue
if ($p) { $p | Stop-Process -Force; $p | % { $_.WaitForExit(15000) | Out-Null } }
Start-Sleep 2
$rel = if ($env:CARGO_TARGET_DIR) { Join-Path $env:CARGO_TARGET_DIR 'release' } else { 'target\release' }
Copy-Item (Join-Path $rel 'autorunnersd.exe'), (Join-Path $rel 'autorunners.exe') $dst -Force
$guiCandidates = @((Join-Path $rel 'autorunners-gui.exe'), 'target\release\autorunners-gui.exe', 'apps\desktop\src-tauri\target\release\autorunners-gui.exe')
if ($env:CARGO_TARGET_DIR) { $guiCandidates += Join-Path $env:CARGO_TARGET_DIR 'release\autorunners-gui.exe' }
$gui = $guiCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if ($gui) { Copy-Item $gui $dst -Force }
# Start detached from this shell (WMI), so closing the terminal never takes the service down.
$r = Invoke-CimMethod Win32_Process -MethodName Create -Arguments @{ CommandLine = "`"$dst\autorunnersd.exe`""; CurrentDirectory = $dst }
"autorunnersd started: pid $($r.ProcessId)"
