# Adds the table t_pair to a P3b sweep fixture (docs/write-plan-p3b.md, bead T5b)
# with the Access database engine, so its Text index pages are laid out by Access:
#   scripts/vm/vmrun.sh scripts/vm/add-p3b-pairs.ps1 -Fixture 'Z:\...\p3b-jet4.mdb' `
#     -Rows 'Z:\...\genleg.pairs' -OutDir 'Z:\...\out'
#   t_pair  seq LONG PK, fam TEXT(40), s TEXT(255) WITH COMPRESSION; ix_asc (s), ix_desc (s DESC)
# Rows file: seq<TAB>family<TAB>hex, from `sweep-rows.py --pairs` (UTF-16 units,
# 4 hex digits each). The fixture is copied, never changed in place; the result
# goes to -OutDir under the same name. Nothing is compacted.
param(
  [Parameter(Mandatory)] [string] $Fixture,
  [Parameter(Mandatory)] [string] $Rows,
  [Parameter(Mandatory)] [string] $OutDir
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = 'C:\jetdb-vm\p3bpair'
New-Item -ItemType Directory $OutDir -Force | Out-Null
# prlctl returns output only at exit, so progress goes to a file the Mac can tail.
$progress = Join-Path $OutDir 'progress.log'
function Log([string] $m) { Add-Content $progress "$(Get-Date -Format 'HH:mm:ss') $m" }
function Say([string] $m) { [Console]::Out.WriteLine($m); [Console]::Out.Flush() }
Log "start $Fixture"
trap { $m = "ERROR line $($_.InvocationInfo.ScriptLineNumber): $($_.Exception.Message) | $($_.InvocationInfo.Line.Trim())"; Log $m; $m; exit 1 }
New-Item -ItemType Directory $work -Force | Out-Null
$leaf = Split-Path $Fixture -Leaf
$path = Join-Path $work $leaf
Copy-Item $Fixture $path -Force

$cn = New-Object -ComObject ADODB.Connection
$cn.Open("Provider=Microsoft.ACE.OLEDB.12.0;Data Source=$path")
foreach ($s in @(
    'CREATE TABLE t_pair (seq LONG, fam TEXT(40), s TEXT(255) WITH COMPRESSION, CONSTRAINT pk_pair PRIMARY KEY (seq))',
    'CREATE INDEX ix_pair_asc ON t_pair (s)',
    'CREATE INDEX ix_pair_desc ON t_pair (s DESC)')) { [void]$cn.Execute($s) }
$cn.Close()

# Late-bound set: `$fld.Value = $v` mis-casts inside functions.
function SetF($rs, [string] $name, $v) {
  $a = New-Object object[] 1
  $a[0] = $v
  [void][System.__ComObject].InvokeMember('Value', [Reflection.BindingFlags]::SetProperty, $null, $rs.Fields.Item($name), $a)
}
function Unhex([string] $h) {
  $sb = New-Object System.Text.StringBuilder
  for ($i = 0; $i -lt $h.Length; $i += 4) { [void]$sb.Append([char][Convert]::ToInt32($h.Substring($i, 4), 16)) }
  return $sb.ToString()
}

$dbe = New-Object -ComObject DAO.DBEngine.120
$lines = [IO.File]::ReadAllLines($Rows)
$db = $dbe.OpenDatabase($path)
Say "SORT $leaf CollatingOrder=$($db.CollatingOrder)"
$ws = $dbe.Workspaces.Item(0)
$ok = 0; $refused = 0
$ws.BeginTrans()
$rs = $db.OpenRecordset('t_pair', 2)
for ($i = 0; $i -lt $lines.Length; $i++) {
  $p = $lines[$i].Split("`t")
  try {
    $rs.AddNew()
    SetF $rs 'seq' ([int]$p[0]); SetF $rs 'fam' $p[1]; SetF $rs 's' (Unhex $p[2])
    $rs.Update()
    $ok++
  } catch {
    $refused++
    Say "REFUSED $($p[0]) $($p[2]) $($_.Exception.Message.Trim())"
    try { $rs.CancelUpdate() } catch { }
  }
  if ($i % 2000 -eq 1999) { $ws.CommitTrans(); $ws.BeginTrans(); Log "pairs $($i + 1) of $($lines.Length)" }
}
$ws.CommitTrans()
$rs.Close()
$db.Close()
Say "COUNT $leaf t_pair=$ok refused=$refused"
Copy-Item $path $OutDir -Force
Say "FIXTURE $leaf $((Get-FileHash $path -Algorithm SHA256).Hash.ToLower())"
Log 'done'
'DONE'
