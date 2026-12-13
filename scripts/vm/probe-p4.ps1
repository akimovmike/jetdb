# P4 DDL probe (docs/write-plan-p4.md, bead D1): lets Access write the DDL shapes
# P4 must reproduce, keeping a before and an after file of every step, so the
# Mac test `p4_probe_census` can diff them. Run from the Mac:
#   scripts/vm/vmrun.sh scripts/vm/probe-p4.ps1 -Testdata 'Z:\...\testdata' `
#     -Fixtures 'Z:\...\crates\jetdb\tests\write-fixtures' -OutDir 'Z:\...\write-fixtures\p4-probe'
# Bases: jet4 (DAO CreateDatabase dbVersion40), jet4x (Access 2002-03 format via
# Access.Application), ace12 (testV2007), ace14 (testV2010), ace14leg
# (calcFieldTestV2010, General legacy header) and the big bases (> 512 pages)
# big-jet4 (p3b-jet4), big-ace14 (p3b-ace14), big-ace14leg (Sports); a big base
# missing from -Fixtures / -Testdata is skipped. Per small base:
#   <b>-0.<ext>        the base as copied
#   <b>-a.<ext>        (a) CREATE TABLE p_all + its indexes on <b>-0
#   <b>-b0.<ext>       tb_plain + tb_memo with 300 rows each (the (b) "before")
#   <b>-b1.<ext>       (b) CREATE INDEX on both tables of <b>-b0
#   <b>-c              (c) CREATE UNIQUE INDEX over duplicates: DAO's error text
#   <b>-d0 / <b>-d     (d) Access.Application open of <b>-0 (control) / <b>-a: OK / TIMEOUT / error
# Big bases get <b>-0 and <b>-a only (step (e) of the plan). Nothing is compacted.
# Every result line goes to report.txt (UTF-8) in -OutDir, progress to progress.log.
param(
  [Parameter(Mandatory)] [string] $Testdata,
  [Parameter(Mandatory)] [string] $Fixtures,
  [Parameter(Mandatory)] [string] $OutDir,
  [int] $OpenTimeoutSec = 300
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = 'C:\jetdb-vm\p4probe'
New-Item -ItemType Directory $OutDir -Force | Out-Null
Remove-Item (Join-Path $OutDir '*') -Recurse -Force -ErrorAction SilentlyContinue
$progress = Join-Path $OutDir 'progress.log'
$report = Join-Path $OutDir 'report.txt'
function Log([string] $m) { Add-Content $progress "$(Get-Date -Format 'HH:mm:ss') $m" }
function Res([string] $m) { Add-Content $report $m -Encoding UTF8; Log $m }
Log 'start'
trap { $m = "ERROR line $($_.InvocationInfo.ScriptLineNumber): $($_.Exception.Message) | $($_.InvocationInfo.Line.Trim())"; Log $m; $m; exit 1 }
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work -Force | Out-Null
$dbe = New-Object -ComObject DAO.DBEngine.120

# Same DDL path as the p3 fixtures (make-p3-fixtures.ps1), which are P4's byte oracle.
function Ddl([string] $path, [string[]] $sql) {
  $cn = New-Object -ComObject ADODB.Connection
  $cn.Open("Provider=Microsoft.ACE.OLEDB.12.0;Data Source=$path")
  try { foreach ($s in $sql) { [void]$cn.Execute($s) } } finally { $cn.Close() }
}

$pAll = @(
  'CREATE TABLE p_all (id COUNTER CONSTRAINT pk PRIMARY KEY, cb BIT, cy BYTE, ci SHORT, cl LONG, cs REAL, cd FLOAT, cc CURRENCY, ct DATETIME, cg GUID, s TEXT(50), m MEMO, o LONGBINARY)',
  'CREATE UNIQUE INDEX [b_idx] ON p_all (cl)',
  'CREATE INDEX [A_idx] ON p_all (ct DESC)',
  'CREATE INDEX [_x] ON p_all (cs) WITH IGNORE NULL',
  'CREATE INDEX [a1] ON p_all (ci) WITH DISALLOW NULL',
  'CREATE INDEX [Z] ON p_all (cy, ct DESC)',
  'CREATE INDEX [Users2_9] ON p_all (s)',
  'CREATE INDEX [Users2C] ON p_all (cd)',
  'CREATE UNIQUE INDEX [ux_ig] ON p_all (cc) WITH IGNORE NULL',
  'CREATE UNIQUE INDEX [ux_rq] ON p_all (cg) WITH DISALLOW NULL',
  # Name-order discriminators: ordinal (lowercased) puts a-c < ab and a1 < A_idx;
  # a word sort that ignores '-' and puts '_' before digits gives the opposite.
  'CREATE INDEX [a-c] ON p_all (s DESC)',
  'CREATE INDEX [ab] ON p_all (cd DESC)'
)

# Required + IgnoreNulls: try Jet SQL first, else DAO; report which path made it.
function RequiredIgnore([string] $path) {
  try {
    Ddl $path @('CREATE INDEX [rq_ig] ON p_all (cb, cl) WITH DISALLOW NULL IGNORE NULL')
    return 'sql'
  } catch {
    $sqlErr = $_.Exception.Message
    $db = $dbe.OpenDatabase($path)
    try {
      $td = $db.TableDefs.Item('p_all')
      $ix = $td.CreateIndex('rq_ig')
      $ix.Fields.Append($ix.CreateField('cb'))
      $ix.Fields.Append($ix.CreateField('cl'))
      $ix.Required = $true; $ix.IgnoreNulls = $true
      $td.Indexes.Append($ix)
      return 'dao (sql: ' + $sqlErr + ')'
    } finally { $db.Close() }
  }
}

function StepA([string] $b, [string] $src, [string] $ext) {
  $a = Join-Path $OutDir "$b-a.$ext"
  Copy-Item $src $a -Force
  Ddl $a $pAll
  Res "$b a ok rq_ig=$(RequiredIgnore $a)"
  return $a
}

function StepB([string] $b, [string] $src, [string] $ext) {
  $b0 = Join-Path $OutDir "$b-b0.$ext"
  Copy-Item $src $b0 -Force
  Ddl $b0 @(
    'CREATE TABLE tb_plain (id LONG CONSTRAINT pk_plain PRIMARY KEY, c LONG, c2 LONG, c3 TEXT(20), c4 LONG)',
    'CREATE INDEX ix_c3 ON tb_plain (c3)',
    'CREATE TABLE tb_memo (id COUNTER CONSTRAINT pk_memo PRIMARY KEY, m MEMO, n LONG, d DATETIME)',
    'CREATE INDEX ix_nd ON tb_memo (n, d DESC)',
    # A table whose tdef carries relationship (type-2) entries: where does a new real section go?
    'CREATE TABLE tb_par (id LONG CONSTRAINT pk_par PRIMARY KEY)',
    'CREATE TABLE tb_child (id LONG CONSTRAINT pk_child PRIMARY KEY, pid LONG, v LONG, CONSTRAINT fk_c FOREIGN KEY (pid) REFERENCES tb_par (id))'
  )
  $db = $dbe.OpenDatabase($b0)
  try {
    foreach ($i in 1..10) { $db.Execute("INSERT INTO tb_par VALUES ($i)", 128) }
    foreach ($i in 1..300) {
      $db.Execute("INSERT INTO tb_plain VALUES ($i, $($i % 37), $i, 'v$('{0:D4}' -f (301 - $i))', $($i % 10))", 128)
      $db.Execute("INSERT INTO tb_memo (m, n, d) VALUES ('memo $i', $($i % 50), #2026-01-01# + $i)", 128)
      $db.Execute("INSERT INTO tb_child VALUES ($i, $(1 + $i % 10), $i)", 128)
    }
  } finally { $db.Close() }
  Res "$b b0 ok rows=300+300+300"
  $b1 = Join-Path $OutDir "$b-b1.$ext"
  Copy-Item $b0 $b1 -Force
  Ddl $b1 @(
    'CREATE INDEX ix_new ON tb_plain (c)',
    'CREATE UNIQUE INDEX ux ON tb_plain (c2, c3 DESC)',
    'CREATE INDEX ix_new2 ON tb_memo (n)',
    'CREATE UNIQUE INDEX ux2 ON tb_memo (d DESC, n)',
    'CREATE INDEX ix_rel ON tb_child (v)'
  )
  Res "$b b1 ok"
  return $b0
}

function StepC([string] $b, [string] $b0, [string] $ext) {
  $c = Join-Path $work "$b-c.$ext"
  Copy-Item $b0 $c -Force
  try { Ddl $c @('CREATE UNIQUE INDEX ux_dup ON tb_plain (c4)'); Res "$b c UNEXPECTED-OK" }
  catch { Res "$b c refused: $($_.Exception.Message)" }
}

# (d) in a child process, so a repair prompt or hang is a timeout, not a stuck run.
$child = Join-Path $work 'open.ps1'
Set-Content $child -Encoding UTF8 @'
param([string] $Path, [string] $Out, [string] $Table)
$ErrorActionPreference = 'Stop'
$app = New-Object -ComObject Access.Application
try {
  $app.AutomationSecurity = 3   # msoAutomationSecurityForceDisable: no VBA or macro runs
  $app.OpenCurrentDatabase($Path)
  if ($Table) {
    $app.DoCmd.OpenTable($Table)
    $app.DoCmd.Close(0, $Table)  # acTable
  }
  $nav = try { $app.CurrentDb().OpenRecordset('SELECT COUNT(*) FROM MSysNavPaneObjectIDs').Fields.Item(0).Value } catch { 'n/a' }
  $app.CloseCurrentDatabase()
  Set-Content $Out "OK forcedisable=3 navpane_rows=$nav"
} catch { Set-Content $Out ("ERROR " + $_.Exception.Message) } finally {
  $app.Quit(); [void][Runtime.InteropServices.Marshal]::ReleaseComObject($app)
}
'@
# One Access open in a child process; returns OK/ERROR text or TIMEOUT.
function OpenAccess([string] $tag, [string] $src, [string] $ext, [string] $table) {
  $d = Join-Path $work "$tag.$ext"
  Copy-Item $src $d -Force
  $out = Join-Path $work "$tag.txt"
  Remove-Item $out -ErrorAction SilentlyContinue
  $ps = "$env:WINDIR\SysWOW64\WindowsPowerShell\v1.0\powershell.exe"
  $argv = @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $child, $d, $out)
  if ($table) { $argv += $table }
  $sw = [Diagnostics.Stopwatch]::StartNew()
  $p = Start-Process $ps -ArgumentList $argv -PassThru -WindowStyle Hidden
  if (-not $p.WaitForExit($OpenTimeoutSec * 1000)) {
    $p | Stop-Process -Force
    Get-Process MSACCESS -ErrorAction SilentlyContinue | Stop-Process -Force
    return "TIMEOUT after $OpenTimeoutSec s"
  }
  $r = if (Test-Path $out) { (Get-Content $out -Raw).Trim() } else { 'NO-OUTPUT' }
  Copy-Item $d (Join-Path $OutDir "$tag.$ext") -Force
  return "$r ($([int]$sw.Elapsed.TotalSeconds) s)"
}

# (d): the control (the untouched base) first, so a slow or broken Access is not read as
# a rejection of the DAO-DDL file; kill gate (ii) fires only if the control opens and -a does not.
function StepD([string] $b, [string] $zero, [string] $a, [string] $ext) {
  $r0 = OpenAccess "$b-d0" $zero $ext ''
  Res "$b d0 $r0"
  $r = OpenAccess "$b-d" $a $ext 'p_all'
  Res "$b d $r"
}

function Small([string] $b, [string] $src, [string] $ext) {
  Log "base $b"
  $zero = Join-Path $OutDir "$b-0.$ext"
  Copy-Item $src $zero -Force
  $a = StepA $b $zero $ext
  $b0 = StepB $b $zero $ext
  StepC $b $b0 $ext
  StepD $b $zero $a $ext
}

# Bases.
$jet4 = Join-Path $work 'jet4.mdb'
$db = $dbe.CreateDatabase($jet4, ';LANGID=0x0409;CP=1252;COUNTRY=0', 64)   # dbVersion40
$db.Close()
Small 'jet4' $jet4 'mdb'

$jet4x = Join-Path $work 'jet4x.mdb'
$app = New-Object -ComObject Access.Application
try {
  $app.AutomationSecurity = 3
  $app.NewCurrentDatabase($jet4x, 10)   # acNewDatabaseFormatAccess2002
  $app.CloseCurrentDatabase()
} finally { $app.Quit(); [void][Runtime.InteropServices.Marshal]::ReleaseComObject($app) }
Small 'jet4x' $jet4x 'mdb'

Small 'ace12' (Join-Path $Testdata 'V2007\testV2007.accdb') 'accdb'
Small 'ace14' (Join-Path $Testdata 'V2010\testV2010.accdb') 'accdb'
Small 'ace14leg' (Join-Path $Testdata 'V2010\calcFieldTestV2010.accdb') 'accdb'

foreach ($big in @(
    @('big-jet4', (Join-Path $Fixtures 'p3b-jet4.mdb'), 'mdb'),
    @('big-ace14', (Join-Path $Fixtures 'p3b-ace14.accdb'), 'accdb'),
    @('big-ace14leg', (Join-Path $Testdata 'saveastext\SportsAdmin\Sports.accdb'), 'accdb'))) {
  if (-not (Test-Path $big[1])) { Res "$($big[0]) skipped: $($big[1]) missing"; continue }
  Log "base $($big[0])"
  $zero = Join-Path $OutDir "$($big[0])-0.$($big[2])"
  Copy-Item $big[1] $zero -Force
  [void](StepA $big[0] $zero $big[2])
}
Res 'DONE'
'DONE'
