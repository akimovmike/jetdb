# Builds the P3b text-key fixtures (docs/write-plan-p3b.md, bead T5) with the
# Access database engine itself, so every Text index page is laid out by Access.
# Run from the Mac, after `sweep-rows.py` has written the rows files (the sort
# order each recipe gives is in the plan's Execution log):
#   scripts/vm/vmrun.sh scripts/vm/make-p3b-fixtures.ps1 -OutDir 'Z:\...\write-fixtures' `
#     -Jet4Recipe dao40 -Ace12Recipe 'copy:Z:\...\testV2007.accdb' -Ace14Recipe 'app:1033' `
#     -SweepGenleg 'Z:\...\genleg.rows' -SweepGen 'Z:\...\gen.rows' `
#     -SweepGenlegIn jet4 -SweepGenIn ace14 [-GenRecipe 'app:...'] [-TextRows 3000]
# Recipes (how a new empty database is made): dao40 and dao120 = DAO CreateDatabase
# (dbVersion40 / dbVersion120, ';LANGID=0x0409;CP=1252;COUNTRY=0'); copy:<path> = a
# copy of that file; app:<sortoption> = Access.Application SetOption "New Database
# Sort Order" then NewCurrentDatabase (the option is restored afterwards).
# Writes p3b-jet4.mdb, p3b-ace12.accdb and p3b-ace14.accdb to -OutDir. The General
# legacy rows file goes into the cohort named by -SweepGenlegIn, the General rows
# file into -SweepGenIn. If both name the same cohort, the General sweep goes into
# an extra database p3b-<cohort>-gen.<ext> built with -GenRecipe (required then).
# Each file gets t_text; the sweep files also get t_sweep and t_sweep2:
#   t_text    id LONG, s TEXT(255) WITH COMPRESSION PK, n LONG, su TEXT(255) (uncompressed
#             twin of s), t TEXT(100), tc TEXT(100); unique (n, s), t WITH IGNORE NULL,
#             non-unique tc (the case twins; s and su cannot hold them: s is the PK and
#             su = s), su DESC. -TextRows + 1 rows (the +1 is the empty string in s).
#   t_sweep   seq LONG PK, fam TEXT(40), s TEXT(255) WITH COMPRESSION; ix_asc (s), ix_desc (s DESC)
#   t_sweep2  n LONG, s TEXT(255) WITH COMPRESSION; unique (n, s); the 'long:' rows
# Rows files: seq<TAB>family<TAB>hex (UTF-16 units, 4 hex digits each).
# Probes run on a scratch copy of each file. Nothing is compacted.
param(
  [Parameter(Mandatory)] [string] $OutDir,
  [Parameter(Mandatory)] [string] $Jet4Recipe,
  [Parameter(Mandatory)] [string] $Ace12Recipe,
  [Parameter(Mandatory)] [string] $Ace14Recipe,
  [string] $SweepGenleg = '',
  [string] $SweepGen = '',
  [ValidateSet('', 'jet4', 'ace12', 'ace14')] [string] $SweepGenlegIn = '',
  [ValidateSet('', 'jet4', 'ace12', 'ace14')] [string] $SweepGenIn = '',
  [string] $GenRecipe = '',
  [int] $TextRows = 3000
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = 'C:\jetdb-vm\p3bfix'
$locale = ';LANGID=0x0409;CP=1252;COUNTRY=0'
$opt = 'New Database Sort Order'
# prlctl returns output only at exit, so progress goes to a file the Mac can tail.
New-Item -ItemType Directory $OutDir -Force | Out-Null
$progress = Join-Path $OutDir 'progress.log'
function Log([string] $m) { Add-Content $progress "$(Get-Date -Format 'HH:mm:ss') $m" }
Log 'start'
trap { $m = "ERROR line $($_.InvocationInfo.ScriptLineNumber): $($_.Exception.Message) | $($_.InvocationInfo.Line.Trim())"; Log $m; $m; exit 1 }
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work -Force | Out-Null
$dbe = New-Object -ComObject DAO.DBEngine.120
Log 'dao ok'

function Say([string] $m) { [Console]::Out.WriteLine($m); [Console]::Out.Flush() }

function Ddl([string] $path, [string[]] $sql) {
  $cn = New-Object -ComObject ADODB.Connection
  $cn.Open("Provider=Microsoft.ACE.OLEDB.12.0;Data Source=$path")
  foreach ($s in $sql) { [void]$cn.Execute($s) }
  $cn.Close()
}

# Late-bound set: `$fld.Value = $v` mis-casts inside functions.
function SetF($rs, [string] $name, $v) {
  $a = New-Object object[] 1
  $a[0] = $v
  [void][System.__ComObject].InvokeMember('Value', [Reflection.BindingFlags]::SetProperty, $null, $rs.Fields.Item($name), $a)
}

# --- how a new empty database is made --------------------------------------
function NewDb([string] $recipe, [string] $path) {
  Remove-Item $path -Force -ErrorAction SilentlyContinue
  if ($recipe -eq 'dao40' -or $recipe -eq 'dao120') {
    $version = 64
    if ($recipe -eq 'dao120') { $version = 128 }
    $db = $dbe.CreateDatabase($path, $locale, $version)
    $db.Close()
  } elseif ($recipe.StartsWith('copy:')) {
    Copy-Item $recipe.Substring(5) $path -Force
  } elseif ($recipe.StartsWith('app:')) {
    $v = $recipe.Substring(4)
    if ($v -match '^\d+$') { $val = [int]$v } else { $val = $v }
    $app = New-Object -ComObject Access.Application
    $orig = $app.GetOption($opt)
    try {
      $app.SetOption($opt, $val)
      $app.NewCurrentDatabase($path)
      $app.CloseCurrentDatabase()
    } finally {
      try { $app.SetOption($opt, $orig) } catch { Say "ERROR restoring option: $($_.Exception.Message.Trim())" }
      try { $app.Quit() } catch { }
      [void][Runtime.InteropServices.Marshal]::ReleaseComObject($app)
    }
  } else { throw "unknown recipe '$recipe'" }
}

# --- schema -------------------------------------------------------------------
$ddlText = @(
  'CREATE TABLE t_text (id LONG, s TEXT(255) WITH COMPRESSION, n LONG, su TEXT(255), t TEXT(100), tc TEXT(100), CONSTRAINT pk_text PRIMARY KEY (s))',
  'CREATE UNIQUE INDEX ux_n_s ON t_text (n, s)',
  'CREATE INDEX ix_t ON t_text (t) WITH IGNORE NULL',
  'CREATE INDEX ix_tc ON t_text (tc)',
  'CREATE INDEX ix_su_desc ON t_text (su DESC)'
)
$ddlSweep = @(
  'CREATE TABLE t_sweep (seq LONG, fam TEXT(40), s TEXT(255) WITH COMPRESSION, CONSTRAINT pk_sweep PRIMARY KEY (seq))',
  'CREATE INDEX ix_asc ON t_sweep (s)',
  'CREATE INDEX ix_desc ON t_sweep (s DESC)',
  'CREATE TABLE t_sweep2 (n LONG, s TEXT(255) WITH COMPRESSION)',
  'CREATE UNIQUE INDEX ux_sweep2 ON t_sweep2 (n, s)'
)

# DDL creates Text columns that refuse the empty string; the fixtures need it.
function AllowEmpty([string] $path, [hashtable] $cols) {
  $db = $dbe.OpenDatabase($path)
  foreach ($t in $cols.Keys) {
    foreach ($c in $cols[$t]) {
      try { $db.TableDefs.Item($t).Fields.Item($c).AllowZeroLength = $true }
      catch { Say "ERROR AllowZeroLength $t.$c : $($_.Exception.Message.Trim())" }
    }
  }
  $db.Close()
}

# --- t_text rows --------------------------------------------------------------
$alphabet = 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789  '
function MakeS([int] $j) {
  $len = 100 + (($j * 37) % 101)                  # 100..200 characters
  [long] $x = ([long]$j * 2654435761L) % 2147483648L
  $chars = New-Object 'char[]' $len
  for ($i = 0; $i -lt $len; $i++) {
    $x = ($x * 1103515245L + 12345L) % 2147483648L
    $chars[$i] = $alphabet[[int]([Math]::Floor($x / 65536) % $alphabet.Length)]
  }
  if ($j % 7 -eq 0) { $chars[10] = [char]0xE9 }   # e acute
  if ($j % 11 -eq 0) { $chars[20] = [char]0xFC }  # u diaeresis
  if ($j % 13 -eq 0) { $chars[25] = [char]0xDF }  # sharp s
  if ($j % 53 -eq 0) { $chars[30] = [char]0x65E5 } # CJK: this value cannot be stored compressed
  $s = (-join $chars) + ('{0:D5}' -f $j)  # the number makes s unique, whatever the letters
  if ($j % 250 -eq 3) { $s = $s + (' ' * (1 + $j % 3)) }   # trailing spaces
  return $s
}

function FillText([string] $path) {
  Log "t_text $path"
  $db = $dbe.OpenDatabase($path)
  $ws = $dbe.Workspaces.Item(0)
  $ws.BeginTrans()
  $rs = $db.OpenRecordset('t_text', 2)
  for ($i = 0; $i -lt $TextRows; $i++) {
    $j = ($i * 7919) % $TextRows                   # scattered insertion order
    $s = MakeS $j
    $rs.AddNew()
    SetF $rs 'id' ($j + 1)
    SetF $rs 's' $s
    SetF $rs 'n' ($j % 40)
    SetF $rs 'su' $s
    if ($j % 5 -ne 0) {                            # t: null on every 5th row
      if ($j % 97 -eq 1) { SetF $rs 't' '' }
      elseif ($j % 13 -eq 2) { SetF $rs 't' ("t$($j % 300)  ") }
      else { SetF $rs 't' ("t$($j % 300) item") }
    }
    $k = [int][Math]::Floor($j / 2)                # case twins: j = 2k and 2k+1 share a base
    $base = "Case Twin $k"
    if ($k % 5 -eq 0) { $base = $base + ' ' + [char]0xC9 + 'cole' }
    switch ($j % 4) { 0 { $tc = $base } 1 { $tc = $base.ToUpper() } 2 { $tc = $base.ToLower() } 3 { $tc = $base } }
    SetF $rs 'tc' $tc
    $rs.Update()
    if ($i % 1000 -eq 999) { $ws.CommitTrans(); $ws.BeginTrans(); Log "t_text $($i + 1)" }
  }
  $rs.AddNew()                                     # the empty string, once (a PK holds it once)
  SetF $rs 'id' ($TextRows + 1); SetF $rs 's' ''; SetF $rs 'n' 0; SetF $rs 'su' ''; SetF $rs 't' ''; SetF $rs 'tc' ''
  $rs.Update()
  $ws.CommitTrans()
  $rs.Close()
  $db.Close()
}

# --- sweep rows ---------------------------------------------------------------
function Unhex([string] $h) {
  $sb = New-Object System.Text.StringBuilder
  for ($i = 0; $i -lt $h.Length; $i += 4) { [void]$sb.Append([char][Convert]::ToInt32($h.Substring($i, 4), 16)) }
  return $sb.ToString()
}
# n of a t_sweep2 row from its family 'long:<kind>:<k>'.
$kindNo = @{ cjk = 1; accent = 2; Z = 3; U = 4; mixed = 5; digest = 6; digestx = 7; digestU = 8 }
function KindNo([string] $fam) {
  $kind = $fam.Split(':')[1]
  if ($kindNo.ContainsKey($kind)) { return [int]$kindNo[$kind] }
  return 99
}

function FillSweep([string] $path, [string] $rowsFile) {
  Log "sweep $path from $rowsFile"
  $lines = [IO.File]::ReadAllLines($rowsFile)
  $db = $dbe.OpenDatabase($path)
  $ws = $dbe.Workspaces.Item(0)
  $ok1 = 0; $ok2 = 0; $refused = 0
  $ws.BeginTrans()
  $r1 = $db.OpenRecordset('t_sweep', 2)
  $r2 = $db.OpenRecordset('t_sweep2', 2)
  for ($i = 0; $i -lt $lines.Length; $i++) {
    $p = $lines[$i].Split("`t")
    $seq = [int]$p[0]; $fam = $p[1]; $hex = $p[2]
    $v = Unhex $hex
    $long = $fam.StartsWith('long:')
    if ($long) { $rs = $r2 } else { $rs = $r1 }
    try {
      $rs.AddNew()
      if ($long) { SetF $rs 'n' (KindNo $fam) } else { SetF $rs 'seq' $seq; SetF $rs 'fam' $fam }
      SetF $rs 's' $v
      $rs.Update()
      if ($long) { $ok2++ } else { $ok1++ }
    } catch {
      $refused++
      Say "REFUSED $seq $hex $($_.Exception.Message.Trim())"
      try { $rs.CancelUpdate() } catch { }
    }
    if ($i % 2000 -eq 1999) { $ws.CommitTrans(); $ws.BeginTrans(); Log "sweep $($i + 1) of $($lines.Length)" }
  }
  $ws.CommitTrans()
  $r1.Close(); $r2.Close()
  $db.Close()
  Say "COUNT $(Split-Path $path -Leaf) t_sweep=$ok1 t_sweep2=$ok2 refused=$refused"
}

# --- probes: a scratch copy per file -------------------------------------------
# A unique Text index: does it accept the second value? 'accepted' or the DAO error.
function Probe([string] $path) {
  $leaf = Split-Path $path -Leaf
  $p = Join-Path $work ('probe' + [IO.Path]::GetExtension($path))
  Copy-Item $path $p -Force
  $cases = @(
    @('case_twin', 'abc', 'ABC'),
    @('trailing_space', 'abc', 'abc  '),
    @('case_pair_0186_0254', [string][char]0x186, [string][char]0x254),
    @('empty_vs_space', '', ' ')
  )
  $sql = @()
  foreach ($c in $cases) {
    $sql += "CREATE TABLE q_$($c[0]) (u TEXT(20) WITH COMPRESSION)"
    $sql += "CREATE UNIQUE INDEX ux_$($c[0]) ON q_$($c[0]) (u)"
  }
  Ddl $p $sql
  $cols = @{}
  foreach ($c in $cases) { $cols["q_$($c[0])"] = @('u') }
  AllowEmpty $p $cols
  $db = $dbe.OpenDatabase($p)
  Say "SORT $leaf CollatingOrder=$($db.CollatingOrder)"
  foreach ($c in $cases) {
    $rs = $db.OpenRecordset("q_$($c[0])", 2)
    $answer = 'accepted'
    for ($k = 1; $k -le 2; $k++) {
      try { $rs.AddNew(); SetF $rs 'u' $c[$k]; $rs.Update() }
      catch { $answer = "refused (value $k): " + $_.Exception.Message.Trim(); try { $rs.CancelUpdate() } catch { } }
    }
    $rs.Close()
    Say "PROBE $($c[0]) ${leaf}: $answer"
  }
  $db.Close()
  Remove-Item $p -Force
}

# --- the files ----------------------------------------------------------------
$jobs = @()
$ext = @{ jet4 = 'mdb'; ace12 = 'accdb'; ace14 = 'accdb' }
$recipe = @{ jet4 = $Jet4Recipe; ace12 = $Ace12Recipe; ace14 = $Ace14Recipe }
foreach ($cohort in 'jet4', 'ace12', 'ace14') {
  $rowsFile = ''
  if ($SweepGenlegIn -eq $cohort) { $rowsFile = $SweepGenleg }
  elseif ($SweepGenIn -eq $cohort -and $SweepGenlegIn -ne $cohort) { $rowsFile = $SweepGen }
  $jobs += , @("p3b-$cohort.$($ext[$cohort])", $recipe[$cohort], $rowsFile)
}
if ($SweepGenIn -ne '' -and $SweepGenIn -eq $SweepGenlegIn) {
  if ($GenRecipe -eq '') { throw '-GenRecipe is required when -SweepGenIn equals -SweepGenlegIn' }
  $jobs += , @("p3b-$SweepGenIn-gen.$($ext[$SweepGenIn])", $GenRecipe, $SweepGen)
}

foreach ($j in $jobs) {
  $leaf = $j[0]
  $path = Join-Path $work $leaf
  Log "new $leaf with $($j[1])"
  NewDb $j[1] $path
  $sql = $ddlText
  $zls = @{ t_text = @('s', 'su', 't', 'tc') }
  if ($j[2] -ne '') { $sql = $ddlText + $ddlSweep; $zls['t_sweep'] = @('s'); $zls['t_sweep2'] = @('s') }
  Ddl $path $sql
  AllowEmpty $path $zls
  $db = $dbe.OpenDatabase($path)
  Say "SORT $leaf CollatingOrder=$($db.CollatingOrder)"
  $db.Close()
  FillText $path
  if ($j[2] -ne '') { FillSweep $path $j[2] }
  Log "probe $leaf"
  Probe $path
  Copy-Item $path $OutDir -Force
  Say "FIXTURE $leaf $((Get-FileHash $path -Algorithm SHA256).Hash.ToLower())"
}
Log 'done'
'DONE'
