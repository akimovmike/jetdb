# Builds the P3a write-test fixtures (docs/write-plan-p3a.md, bead B1) with the
# Access database engine itself, so every index page in them is laid out by
# Access. Run from the Mac:
#   scripts/vm/vmrun.sh scripts/vm/make-p3-fixtures.ps1 -Ace12 'Z:\...\testV2007.accdb' `
#     -Ace14 'Z:\...\testV2010.accdb' -OutDir 'Z:\...\write-fixtures' [-WideRows 15000]
# Writes p3-jet4.mdb (a new Jet4 database), p3-ace12.accdb and p3-ace14.accdb
# (copies of -Ace12 / -Ace14, which keep their format) to -OutDir, each with:
#   k_auto_noidx  Long AutoNumber, no index; 10 rows
#   k_auto        AutoNumber PK + IGNORE NULL, descending, unique, boolean,
#                 unique composite (n, d DESC) and DISALLOW NULL indexes; 50 rows
#   k_wide        PK over 8 DOUBLE + 1 LONG (81-byte leaf entries, so a level-2
#                 tree); -WideRows rows inserted in scattered key order
#   k_empty       LONG PK, no rows
#   k_guid        GUID PK (not AutoNumber); 30 rows
#   k_guidauto    ReplicationID AutoNumber (GUID); 3 rows
#   k_random      Long AutoNumber with DefaultValue GenUniqueID(); 5 rows
#   k_rel_parent / k_rel_child   enforced relationship; 5 / 10 rows
# It also probes, on a scratch copy, whether Access lets a unique index without
# IGNORE NULL hold two all-null keys, or two keys with the same partial null.
# Nothing is compacted.
param(
  [Parameter(Mandatory)] [string] $Ace12,
  [Parameter(Mandatory)] [string] $Ace14,
  [Parameter(Mandatory)] [string] $OutDir,
  [int] $WideRows = 15000
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = 'C:\jetdb-vm\p3fix'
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


$ddl = @(
  'CREATE TABLE k_auto_noidx (id COUNTER, t TEXT(20))',
  'CREATE TABLE k_auto (id COUNTER CONSTRAINT pk_auto PRIMARY KEY, n LONG, d DATETIME, m CURRENCY, b BIT, f FLOAT, s REAL, bt BYTE, si SHORT)',
  'CREATE INDEX ix_n ON k_auto (n) WITH IGNORE NULL',
  'CREATE INDEX ix_d ON k_auto (d DESC)',
  'CREATE UNIQUE INDEX ix_m ON k_auto (m)',
  'CREATE INDEX ix_b ON k_auto (b)',
  'CREATE UNIQUE INDEX ix_nd ON k_auto (n, d DESC)',
  'CREATE INDEX ix_si ON k_auto (si) WITH DISALLOW NULL',
  'CREATE TABLE k_wide (c1 FLOAT, c2 FLOAT, c3 FLOAT, c4 FLOAT, c5 FLOAT, c6 FLOAT, c7 FLOAT, c8 FLOAT, k LONG, CONSTRAINT pk_wide PRIMARY KEY (c1, c2, c3, c4, c5, c6, c7, c8, k))',
  'CREATE TABLE k_empty (id LONG CONSTRAINT pk_empty PRIMARY KEY, v LONG)',
  'CREATE TABLE k_guid (g GUID CONSTRAINT pk_guid PRIMARY KEY, v LONG)',
  'CREATE TABLE k_rel_parent (id LONG CONSTRAINT pk_relp PRIMARY KEY, name TEXT(20))',
  'CREATE TABLE k_rel_child (id LONG CONSTRAINT pk_relc PRIMARY KEY, pid LONG, CONSTRAINT fk_rel FOREIGN KEY (pid) REFERENCES k_rel_parent (id))'
)

# DAO-only shapes: a GUID AutoNumber and a Random Long AutoNumber.
function DaoTables($db) {
  $td = $db.CreateTableDef('k_guidauto')
  $f = $td.CreateField('id', 15)                 # dbGUID
  $f.Attributes = 1                              # dbFixedField; DAO refuses dbAutoIncrField on a GUID
  $f.DefaultValue = 'GenGUID()'
  $td.Fields.Append($f)
  $td.Fields.Append($td.CreateField('v', 4))     # dbLong
  $ix = $td.CreateIndex('pk_guidauto'); $ix.Primary = $true
  $ix.Fields.Append($ix.CreateField('id')); $td.Indexes.Append($ix)
  $db.TableDefs.Append($td)

  $td = $db.CreateTableDef('k_random')
  $f = $td.CreateField('id', 4)
  $f.Attributes = 16 + 1                         # dbAutoIncrField + dbFixedField
  $f.DefaultValue = 'GenUniqueID()'
  $td.Fields.Append($f)
  $td.Fields.Append($td.CreateField('v', 4))
  $db.TableDefs.Append($td)
}

function Fill([string] $path) {
  Log "fill $path"
  $db = $dbe.OpenDatabase($path)
  DaoTables $db
  $ws = $dbe.Workspaces.Item(0)

  $rs = $db.OpenRecordset('k_auto_noidx', 2)
  for ($i = 1; $i -le 10; $i++) { $rs.AddNew(); SetF $rs 't' "row $i"; $rs.Update() }
  $rs.Close()

  # n null on i%10==0 (IGNORE NULL skips them); d null on i==10 (the one all-null
  # (n, d) key) and on i%7==0 (partial nulls, all distinct); m null once.
  $rs = $db.OpenRecordset('k_auto', 2)
  for ($i = 1; $i -le 50; $i++) {
    $rs.AddNew()
    if ($i % 10 -ne 0) { SetF $rs 'n' ($i * 3) }
    if ($i -ne 10 -and $i % 7 -ne 0) {
      $dv = ([DateTime]'2026-01-01').AddDays($i * 11 % 50).AddHours($i)
      SetF $rs 'd' $dv
    }
    if ($i -ne 25) { SetF $rs 'm' ([decimal]($i * 1.25)) }
    SetF $rs 'b' ($i % 2 -eq 0); SetF $rs 'f' ($i * 0.5 - 7); SetF $rs 's' ([single]($i * 0.25))
    SetF $rs 'bt' ([byte]($i * 5 % 256)); SetF $rs 'si' ([int16]($i - 20))
    $rs.Update()
  }
  $rs.Close()

  # DAO takes a GUID only as the literal '{guid {...}}'; a bare string or bytes is a conversion error.
  $rs = $db.OpenRecordset('k_guid', 2)
  for ($i = 1; $i -le 30; $i++) {
    $g = [Guid]::new([int]($i * 7919), [int16]0x1234, [int16]0x4321, [byte[]](0x80, 0, 0, 0, 0, 0, [byte]($i * 37 % 256), [byte]$i))
    $rs.AddNew(); SetF $rs 'g' ('{guid ' + $g.ToString('B') + '}'); SetF $rs 'v' $i; $rs.Update()
  }
  $rs.Close()

  $ws.BeginTrans()
  $rs = $db.OpenRecordset('k_wide', 2)
  for ($i = 0; $i -lt $WideRows; $i++) {
    $j = ($i * 7919) % $WideRows                  # scattered insertion order
    $rs.AddNew()
    SetF $rs 'c1' ([double]($j % 97)); SetF $rs 'c2' ([double]($j % 89) * 1.5); SetF $rs 'c3' ([double]($j % 83) - 40)
    SetF $rs 'c4' ([double]($j % 79) / 4); SetF $rs 'c5' ([double]($j % 73) * -2); SetF $rs 'c6' ([double]($j % 71))
    SetF $rs 'c7' ([double]($j % 67) + 0.125); SetF $rs 'c8' ([double]($j % 61)); SetF $rs 'k' $j
    $rs.Update()
    if ($i % 2000 -eq 1999) { $ws.CommitTrans(); $ws.BeginTrans(); Log "k_wide $($i + 1)" }
  }
  $ws.CommitTrans()
  $rs.Close()

  foreach ($t in 'k_guidauto', 'k_random') {
    $rs = $db.OpenRecordset($t, 2)
    for ($i = 1; $i -le 5; $i++) { if ($t -eq 'k_guidauto' -and $i -gt 3) { break }; $rs.AddNew(); SetF $rs 'v' $i; $rs.Update() }
    $rs.Close()
  }
  $rs = $db.OpenRecordset('k_rel_parent', 2)
  for ($i = 1; $i -le 5; $i++) { $rs.AddNew(); SetF $rs 'id' $i; SetF $rs 'name' "parent $i"; $rs.Update() }
  $rs.Close()
  $rs = $db.OpenRecordset('k_rel_child', 2)
  for ($i = 1; $i -le 10; $i++) { $rs.AddNew(); SetF $rs 'id' $i; SetF $rs 'pid' (($i % 5) + 1); $rs.Update() }
  $rs.Close()

  # What marks a Random AutoNumber, a Required index, a GUID AutoNumber.
  foreach ($t in 'k_random', 'k_guidauto') {
    $f = $db.TableDefs.Item($t).Fields.Item("id")
    "PROP $t.id Attributes=$($f.Attributes) DefaultValue=$($f.DefaultValue) Type=$($f.Type)"
  }
  foreach ($ix in $db.TableDefs.Item("k_auto").Indexes) {
    "PROP k_auto.$($ix.Name) Primary=$($ix.Primary) Unique=$($ix.Unique) IgnoreNulls=$($ix.IgnoreNulls) Required=$($ix.Required) Foreign=$($ix.Foreign)"
  }
  $db.Close()
}

# Probe: may a unique index without IGNORE NULL repeat an all-null key, or a
# key with the same partial null? Each answer is 'accepted' or the DAO error.
function Probe([string] $path) {
  $p = Join-Path $work ('probe' + [IO.Path]::GetExtension($path))
  Copy-Item $path $p -Force
  Ddl $p @(
    'CREATE TABLE q_allnull (x LONG, t TEXT(5))', 'CREATE UNIQUE INDEX ux_a ON q_allnull (x)',
    'CREATE TABLE q_partial (x LONG, y LONG)', 'CREATE UNIQUE INDEX ux_p ON q_partial (x, y)'
  )
  $db = $dbe.OpenDatabase($p)
  foreach ($case in @(@('q_allnull', 'allnull'), @('q_partial', 'partialnull'))) {
    $rs = $db.OpenRecordset($case[0], 2)
    $answer = 'accepted'
    for ($k = 1; $k -le 2; $k++) {
      try {
        $rs.AddNew()
        if ($case[0] -eq 'q_allnull') { SetF $rs 't' "r$k" } else { SetF $rs 'x' 1 }
        $rs.Update()
      } catch { $answer = 'refused: ' + $_.Exception.Message.Trim(); $rs.CancelUpdate() }
    }
    $rs.Close()
    "PROBE $($case[1]) $(Split-Path $path -Leaf): $answer"
  }
  $db.Close()
  Remove-Item $p -Force
}

$jet4 = Join-Path $work 'p3-jet4.mdb'
$db = $dbe.CreateDatabase($jet4, ';LANGID=0x0409;CP=1252;COUNTRY=0', 64)    # dbVersion40
$db.Close()
# PowerShell names are case-insensitive: $out12 must not be spelled $ace12.
$out12 = Join-Path $work 'p3-ace12.accdb'
Copy-Item $Ace12 $out12
$out14 = Join-Path $work 'p3-ace14.accdb'
Copy-Item $Ace14 $out14
New-Item -ItemType Directory $OutDir -Force | Out-Null
foreach ($p in $jet4, $out12, $out14) {
  Log "ddl $p"
  Ddl $p $ddl
  Fill $p
  Log "probe $p"
  Probe $p
  Copy-Item $p $OutDir -Force
  "FIXTURE $(Split-Path $p -Leaf) $((Get-FileHash $p -Algorithm SHA256).Hash.ToLower())"
}
Log 'done'
'DONE'
