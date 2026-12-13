# P4 probe, CREATE INDEX on a big file (docs/write-plan-p4.md, G7; review of D5): on
# copies of three files of 512 pages or more, DAO runs CREATE INDEX on a table with rows,
# so the Mac census (tests_ddl.rs, p4_bigindex_census) can read where Access puts the new
# tree and what start its inline usage map gets. Run from the Mac:
#   bash scripts/vm/vmrun.sh scripts/vm/probe-p4-bigindex.ps1 -Src 'Z:\...\jetdb-write' -Out 'Z:\...\p4-probe\bigidx'
# Per step: <name>-0 (the copy before) and <name>-1 (after) in -Out, one line in report.txt.
# This file is ASCII: PowerShell 5.1 reads a BOM-less script in the ANSI code page.
param([Parameter(Mandatory)] [string] $Src, [Parameter(Mandatory)] [string] $Out)
$ErrorActionPreference = 'Stop'
$work = 'C:\jetdb-vm\bigidx'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work -Force | Out-Null
New-Item -ItemType Directory $Out -Force | Out-Null
$report = Join-Path $Out 'report.txt'
Remove-Item $report -ErrorAction SilentlyContinue
function Res([string] $m) { Add-Content $report $m -Encoding UTF8; $m }

$fx = Join-Path $Src 'crates\jetdb\tests\write-fixtures'
$steps = @(
  @{ name = 'jet4-text';   file = (Join-Path $fx 'p3b-jet4.mdb');    ext = 'mdb';   sql = 'CREATE INDEX ix_vm_n ON t_text (n)' },
  @{ name = 'jet4-sweep';  file = (Join-Path $fx 'p3b-jet4.mdb');    ext = 'mdb';   sql = 'CREATE INDEX ix_vm_fam ON t_sweep (fam)' },
  @{ name = 'ace14-text';  file = (Join-Path $fx 'p3b-ace14.accdb'); ext = 'accdb'; sql = 'CREATE INDEX ix_vm_n ON t_text (n)' },
  @{ name = 'ace14-sweep'; file = (Join-Path $fx 'p3b-ace14.accdb'); ext = 'accdb'; sql = 'CREATE INDEX ix_vm_fam ON t_sweep (fam)' },
  @{ name = 'sports';      file = (Join-Path $Src 'testdata\saveastext\SportsAdmin\Sports.accdb'); ext = 'accdb'; sql = 'CREATE INDEX ix_vm_pts ON [Points-House-Cumulative] (Points)' }
)
$dbe = New-Object -ComObject DAO.DBEngine.120
foreach ($st in $steps) {
  $before = Join-Path $work ("{0}-0.{1}" -f $st.name, $st.ext)
  $after = Join-Path $work ("{0}-1.{1}" -f $st.name, $st.ext)
  try {
    Copy-Item $st.file $before -Force
    Copy-Item $st.file $after -Force
    $t0 = Get-Date
    $db = $dbe.OpenDatabase($after)
    $db.Execute($st.sql, 128)   # dbFailOnError
    $db.Close()
    [void][Runtime.InteropServices.Marshal]::ReleaseComObject($db)
    Copy-Item $before $Out -Force
    Copy-Item $after $Out -Force
    Res ("{0} OK {1} ({2:N0} s)" -f $st.name, $st.sql, ((Get-Date) - $t0).TotalSeconds)
  } catch {
    Res ("{0} ERROR {1}: {2}" -f $st.name, $st.sql, $_.Exception.Message)
  }
}
Res 'DONE'
