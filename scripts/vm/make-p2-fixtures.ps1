# Builds the P2 write-test fixtures (docs/write-plan-p2.md, bead B1) with the
# Access database engine itself, so every page in them is laid out by Access.
# Run from the Mac:
#   scripts/vm/vmrun.sh scripts/vm/make-p2-fixtures.ps1 -Ace14 'Z:\...\testV2010.accdb' -OutDir 'Z:\...\write-fixtures'
# Writes p2-jet4.mdb (a new Jet4 database) and p2-ace14.accdb (a copy of
# -Ace14, which keeps its ACE14 format) to -OutDir, each with four tables:
#   p2_types    one column of every type P2 writes, no index; 3 seed rows
#   p2_keyed    id LONG primary key; 60 rows with long names (pages nearly full)
#   p2_textkey  code TEXT(10) primary key; 40 rows
#   p2_empty    no index, no rows
# Tables are made through ADO (Jet SQL in ANSI-92 mode is the only DDL with
# DECIMAL(p,s)), rows through DAO. Nothing is compacted.
param([Parameter(Mandatory)] [string] $Ace14, [Parameter(Mandatory)] [string] $OutDir)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = 'C:\jetdb-vm\p2fix'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work -Force | Out-Null
$dbe = New-Object -ComObject DAO.DBEngine.120

function Ddl([string] $path, [string[]] $sql) {
  $cn = New-Object -ComObject ADODB.Connection
  $cn.Open("Provider=Microsoft.ACE.OLEDB.12.0;Data Source=$path")
  foreach ($s in $sql) { [void]$cn.Execute($s) }
  $cn.Close()
}

# Late-bound set: `$fld.Value = $v` mis-casts inside functions, and @($v) would unroll a byte[].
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

function Letters([int] $n, [int] $seed) {
  $c = 'abcdefghijklmnopqrstuvwxyz'
  $sb = New-Object System.Text.StringBuilder
  for ($i = 0; $i -lt $n; $i++) { [void]$sb.Append($c[($i + $seed) % 26]) }
  $sb.ToString()
}

$ddl = @(
  'CREATE TABLE p2_types (cBool BIT, cByte BYTE, cInt SHORT, cLong LONG, cSingle REAL, cDouble FLOAT, cCur CURRENCY, cDate DATETIME, cGuid GUID, cDec DECIMAL(18,4), cText TEXT(255) WITH COMPRESSION, cMemo MEMO WITH COMPRESSION, cBin BINARY(16), cOle LONGBINARY, tag TEXT(20))',
  'CREATE TABLE p2_keyed (id LONG CONSTRAINT pk_keyed PRIMARY KEY, name TEXT(255), [note] MEMO, amt CURRENCY)',
  'CREATE TABLE p2_textkey (code TEXT(10) CONSTRAINT pk_textkey PRIMARY KEY, name TEXT(255), [note] MEMO)',
  'CREATE TABLE p2_empty (n LONG, s TEXT(50))'
)

function Fill([string] $path) {
  $db = $dbe.OpenDatabase($path)
  $rs = $db.OpenRecordset('p2_types', 2)                                  # dbOpenDynaset
  $rs.AddNew()
  SetF $rs 'cBool' $true; SetF $rs 'cByte' ([byte]7); SetF $rs 'cInt' ([int16]-1234)
  SetF $rs 'cLong' 123456789; SetF $rs 'cSingle' ([single]1.5); SetF $rs 'cDouble' (-2.25e10)
  SetF $rs 'cCur' ([decimal]1234.5678); SetF $rs 'cDate' ([DateTime]'2026-12-10 11:00:00')
  SetF $rs 'cGuid' '{6F9619FF-8B86-D011-B42D-00C04FC964FF}'; SetF $rs 'cDec' ([decimal]'12345678901234.5678')
  # non-ASCII text; built from char codes because the .ps1 is read in the ANSI code page
  SetF $rs 'cText' "h$([char]0xE9)llo w$([char]0xF6)rld"; SetF $rs 'cMemo' 'memo seed one'
  SetF $rs 'cBin' (Bytes 16 0); SetF $rs 'cOle' (Bytes 100 3); SetF $rs 'tag' 'seed1'
  $rs.Update()
  $rs.AddNew()
  SetF $rs 'cBool' $false; SetF $rs 'tag' 'seed2'
  $rs.Update()
  $rs.AddNew()
  SetF $rs 'cDate' ([DateTime]'1899-12-29 18:00:00'); SetF $rs 'cDec' ([decimal]'-0.0001')
  SetF $rs 'cText' (Letters 255 1); SetF $rs 'cMemo' (Letters 5000 2)
  SetF $rs 'cOle' (Bytes 9000 5); SetF $rs 'tag' 'seed3'
  $rs.Update()
  $rs.Close()

  $rs = $db.OpenRecordset('p2_keyed', 2)
  for ($i = 1; $i -le 60; $i++) {
    $rs.AddNew()
    SetF $rs 'id' $i; SetF $rs 'name' (Letters (150 + ($i * 37) % 106) $i)
    if ($i % 3 -eq 0) { SetF $rs 'note' "note $i" }
    SetF $rs 'amt' ([decimal]($i * 10.25))
    $rs.Update()
  }
  $rs.Close()

  $rs = $db.OpenRecordset('p2_textkey', 2)
  for ($i = 1; $i -le 40; $i++) {
    $rs.AddNew()
    SetF $rs 'code' ('K{0:D3}' -f $i); SetF $rs 'name' (Letters (20 + $i) $i)
    if ($i % 2 -eq 0) { SetF $rs 'note' "text note $i" }
    $rs.Update()
  }
  $rs.Close()
  $db.Close()
}

$jet4 = Join-Path $work 'p2-jet4.mdb'
$db = $dbe.CreateDatabase($jet4, ';LANGID=0x0409;CP=1252;COUNTRY=0', 64)    # dbVersion40
$db.Close()
$ace = Join-Path $work 'p2-ace14.accdb'
Copy-Item $Ace14 $ace
foreach ($p in $jet4, $ace) {
  Ddl $p $ddl
  Fill $p
  New-Item -ItemType Directory $OutDir -Force | Out-Null
  Copy-Item $p $OutDir -Force
  "FIXTURE $(Split-Path $p -Leaf) $((Get-FileHash $p -Algorithm SHA256).Hash.ToLower())"
}
'DONE'
