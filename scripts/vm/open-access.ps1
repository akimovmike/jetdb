# Opens files in Access.Application (VBA and macros force-disabled), one child process
# per file, so a repair prompt or a hang reads as a timeout. Used by the P4 probe rerun,
# the D4 smoke and D7. Run from the Mac:
#   bash scripts/vm/vmrun.sh scripts/vm/open-access.ps1 -Files 'Z:\...\a.mdb|tbl,Z:\...\b.accdb' `
#     -Report 'Z:\...\open-report.txt'
# Each entry is a path, optionally followed by |<table> to DoCmd.OpenTable it.
# One result line per file goes to -Report (UTF-8): <name> OK ... / ERROR ... / TIMEOUT ...
param(
  [Parameter(Mandatory)] [string] $Files,
  [Parameter(Mandatory)] [string] $Report,
  [int] $TimeoutSec = 900
)
$ErrorActionPreference = 'Stop'
$work = 'C:\jetdb-vm\open'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work -Force | Out-Null
Remove-Item $Report -ErrorAction SilentlyContinue
function Res([string] $m) { Add-Content $Report $m -Encoding UTF8; $m }

$child = Join-Path $work 'open.ps1'
Set-Content $child -Encoding UTF8 @'
param([string] $Path, [string] $Out, [string] $Table)
$ErrorActionPreference = 'Stop'
$app = New-Object -ComObject Access.Application
try {
  $app.AutomationSecurity = 3   # msoAutomationSecurityForceDisable: no VBA or macro runs
  $app.OpenCurrentDatabase($Path)
  $rows = 'n/a'
  if ($Table) {
    $app.DoCmd.OpenTable($Table)
    $app.DoCmd.Close(0, $Table)  # acTable
    $rows = $app.CurrentDb().OpenRecordset("SELECT COUNT(*) FROM [$Table]").Fields.Item(0).Value
  }
  $nav = try { $app.CurrentDb().OpenRecordset('SELECT COUNT(*) FROM MSysNavPaneObjectIDs').Fields.Item(0).Value } catch { 'n/a' }
  $app.CloseCurrentDatabase()
  Set-Content $Out "OK forcedisable=3 table_rows=$rows navpane_rows=$nav"
} catch { Set-Content $Out ("ERROR " + $_.Exception.Message) } finally {
  $app.Quit(); [void][Runtime.InteropServices.Marshal]::ReleaseComObject($app)
}
'@

$ps = "$env:WINDIR\SysWOW64\WindowsPowerShell\v1.0\powershell.exe"
foreach ($entry in $Files.Split(',')) {
  $src, $table = $entry.Split('|')
  $name = Split-Path $src -Leaf
  $d = Join-Path $work $name
  Copy-Item $src $d -Force
  $out = Join-Path $work "$name.txt"
  $argv = @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $child, $d, $out)
  if ($table) { $argv += $table }
  $sw = [Diagnostics.Stopwatch]::StartNew()
  $p = Start-Process $ps -ArgumentList $argv -PassThru -WindowStyle Hidden
  $done = $p.WaitForExit($TimeoutSec * 1000)
  if (-not $done) {
    $p | Stop-Process -Force
    Get-Process MSACCESS -ErrorAction SilentlyContinue | Stop-Process -Force
  }
  # The child writes its result before Quit, so a hang in Quit still leaves it.
  $r = if (Test-Path $out) { (Get-Content $out -Raw).Trim() } else { 'NO-OUTPUT' }
  if (-not $done) { $r = "TIMEOUT after $TimeoutSec s, child said: $r" }
  Res "$name $r ($([int]$sw.Elapsed.TotalSeconds) s)"
}
Res 'DONE'
