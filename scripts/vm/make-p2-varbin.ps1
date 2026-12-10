# Builds the variable-Binary write fixtures with the Access database engine:
# copies of the P2 fixtures (make-p2-fixtures.ps1) with one more table,
#   p2_varbin   tag TEXT(20), vb BINARY(50) stored variable; no index; 3 seed rows
# (Jet SQL BINARY(n) makes a fixed column, so the table is made through DAO
# with dbVariableField). Run from the Mac:
#   scripts/vm/vmrun.sh scripts/vm/make-p2-varbin.ps1 -FixtureDir 'Z:\...\write-fixtures'
# Reads p2-jet4.mdb and p2-ace14.accdb from -FixtureDir, writes p2v-jet4.mdb and
# p2v-ace14.accdb next to them. Nothing is compacted.
param([Parameter(Mandatory)] [string] $FixtureDir)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = 'C:\jetdb-vm\p2varbin'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work -Force | Out-Null
$dbe = New-Object -ComObject DAO.DBEngine.120

function SetF($rs, [string] $name, $v) {
  $a = New-Object object[] 1
  $a[0] = $v
  [void][System.__ComObject].InvokeMember('Value', [Reflection.BindingFlags]::SetProperty, $null, $rs.Fields.Item($name), $a)
}

function Bytes([int] $n, [int] $seed) {
  $b = New-Object byte[] $n
  for ($i = 0; $i -lt $n; $i++) { $b[$i] = [byte](($i * 7 + $seed) % 256) }
  ,$b
}

foreach ($pair in @(@('p2-jet4.mdb', 'p2v-jet4.mdb'), @('p2-ace14.accdb', 'p2v-ace14.accdb'))) {
  $p = Join-Path $work $pair[1]
  Copy-Item (Join-Path $FixtureDir $pair[0]) $p
  $db = $dbe.OpenDatabase($p)
  $td = $db.CreateTableDef('p2_varbin')
  $td.Fields.Append($td.CreateField('tag', 10, 20))            # dbText
  $f = $td.CreateField('vb', 9, 50)                            # dbBinary
  $f.Attributes = 2                                            # dbVariableField
  $td.Fields.Append($f)
  $db.TableDefs.Append($td)
  "ATTR vb $($db.TableDefs.Item('p2_varbin').Fields.Item('vb').Attributes)"
  $rs = $db.OpenRecordset('p2_varbin', 2)
  $rs.AddNew(); SetF $rs 'tag' 'v1'; SetF $rs 'vb' (Bytes 10 1); $rs.Update()
  $rs.AddNew(); SetF $rs 'tag' 'v2'; $rs.Update()
  $rs.AddNew(); SetF $rs 'tag' 'v3'; SetF $rs 'vb' (Bytes 50 3); $rs.Update()
  $rs.Close()
  $db.Close()
  Copy-Item $p $FixtureDir -Force
  "FIXTURE $($pair[1]) $((Get-FileHash $p -Algorithm SHA256).Hash.ToLower())"
}
'DONE'
