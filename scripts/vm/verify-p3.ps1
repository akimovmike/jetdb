# Oracle check for P3a write support (docs/write-plan-p3a.md, bead B9): for every
# .mdb/.accdb in -Dir that has a <file>.values.tsv (written by the ignored test
# emit_p3_vm_outputs into target/vm-p3/), opens a copy through DAO and
#   1. checks every value / count / absent line of the .tsv,
#   2. ORDER: scans each index in order (table-type recordset, .Index, MoveFirst
#      to EOF) and compares it with the order the .tsv lists (ties: the order of
#      the row pointers, so they must match exactly before Compact),
#   3. SEEK: seeks every key of every unique index, the row found has the id,
#   4. AUTONEXT: AddNew on an AutoNumber table gets the id the .tsv expects (the
#      probe row is deleted again),
#   5. MUTATE: 500 inserts with random valid keys and 200 deletes in k_auto and
#      k_wide through Access, then each index of both is scanned and compared with
#      a copy of the table sorted in PowerShell (ORDER_MUT),
#   6. copies the mutated file to <Dir>\mutated\ (for fsck on the Mac), compacts,
#      and checks the lines again (CHECK_COMPACT, ORDER and SEEK again; ties are
#      compared as sets because Compact changes the row pointers; rows the
#      mutation deleted are skipped; rows it added are ignored in the scans).
# Run from the Mac:
#   scripts/vm/vmrun.sh scripts/vm/verify-p3.ps1 -Dir 'Z:\...\vm-p3'
# Output per file: FILE, SHA256_IN, SHA256_MATCH, CHECK n/m, ORDER n/m, SEEK n/m,
# AUTONEXT, MUTATE, ORDER_MUT, SHA256_MUTATED, COMPACT, CHECK_COMPACT n/m,
# ORDER_COMPACT n/m, SEEK_COMPACT n/m, RESULT PASS|FAIL, MISMATCH lines.
# <Dir>\progress.log gets one line per file per phase (prlctl shows output only
# at exit). Exit code 1 if any file FAILs. The .tsv format is documented by the
# test. This file is ASCII: PowerShell 5.1 reads a BOM-less script in the ANSI code page.
param([Parameter(Mandatory)] [string] $Dir)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = 'C:\jetdb-vm\p3verify'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work -Force | Out-Null
$progress = Join-Path $Dir 'progress.log'
function Log([string] $m) { Add-Content $progress "$(Get-Date -Format 'HH:mm:ss') $m" }
Log 'start'
$rnd = New-Object System.Random
$inv = [Globalization.CultureInfo]::InvariantCulture
$sha = [System.Security.Cryptography.SHA256]::Create()
$dbe = New-Object -ComObject DAO.DBEngine.120
$TAB = [char]9

function Release($o) { if ($o) { try { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($o) } catch {} } }
function CloseRs($rs) { if ($rs) { try { $rs.Close() } catch {}; Release $rs } }

# Late-bound set: `$fld.Value = $v` mis-casts inside functions.
function SetF($rs, [string] $name, $v) {
  $a = New-Object object[] 1
  $a[0] = $v
  [void][System.__ComObject].InvokeMember('Value', [Reflection.BindingFlags]::SetProperty, $null, $rs.Fields.Item($name), $a)
}

function Esc([string] $s) {
  $s.Replace('\', '\\').Replace("`t", '\t').Replace("`n", '\n').Replace("`r", '\r')
}

# The text form of DAO field $fld of the .tsv type $type (rules in the test, fn render).
function RenderField($fld, [string] $type) {
  $v = $fld.Value
  if ($null -eq $v -or $v -is [DBNull]) { return '\N' }
  switch ($type) {
    'Bool' { if ($v) { return 'True' } else { return 'False' } }
    { $_ -in 'Byte', 'Int', 'Long' } { return ([int64]$v).ToString($inv) }
    { $_ -in 'Single', 'Double' } { return '~' + ([double]$v).ToString('R', $inv) }
    { $_ -in 'Currency', 'Decimal' } { return ([decimal]$v).ToString('0.####', $inv) }
    'Date' {                                         # as value_text: midnight is the date alone
      $d = [DateTime]$v
      if ($d.TimeOfDay.Ticks -eq 0) { return $d.ToString('yyyy-MM-dd', $inv) }
      return $d.ToString('yyyy-MM-dd HH:mm:ss', $inv)
    }
    'Guid' {
      if ($v -is [byte[]]) { return (New-Object Guid (, $v)).ToString('B').ToUpper() }
      $g = ([string]$v).ToUpper()
      # DAO gives a dbGUID field as the text '{guid {...}}'.
      if ($g -match '^\{GUID (\{[0-9A-F-]{36}\})\}$') { $g = $Matches[1] }
      if (-not $g.StartsWith('{')) { $g = '{' + $g + '}' }
      return $g
    }
    default { return (Esc ([string]$v)) }                                 # Text, Memo
  }
}

function Same([string] $exp, [string] $got) {
  if ($exp.StartsWith('~') -and $got.StartsWith('~')) {
    $e = [double]::Parse($exp.Substring(1), $inv)
    $g = [double]::Parse($got.Substring(1), $inv)
    return ([Math]::Abs($e - $g) -le 1e-6 * [Math]::Max(1.0, [Math]::Abs($e)))
  }
  return ($exp -ceq $got)
}

# A key part "Type:text" of a seek line as the value DAO's Seek takes.
function KeyValue([string] $part, [bool] $bare) {
  $i = $part.IndexOf(':')
  $type = $part.Substring(0, $i); $t = $part.Substring($i + 1)
  switch ($type) {
    'Bool' { return ($t -eq 'True') }
    'Byte' { return [byte]::Parse($t, $inv) }
    'Int' { return [int16]::Parse($t, $inv) }
    'Long' { return [int]::Parse($t, $inv) }
    'Single' { return [single]::Parse($t.TrimStart('~'), $inv) }
    'Double' { return [double]::Parse($t.TrimStart('~'), $inv) }
    'Currency' { return [decimal]::Parse($t, $inv) }
    'Date' { return [DateTime]::ParseExact($t, [string[]]@('yyyy-MM-dd', 'yyyy-MM-dd HH:mm:ss'), $inv, 'None') }
    'Guid' { if ($bare) { return $t } else { return ('{guid ' + $t + '}') } }
    default { throw "key of type $type" }
  }
}

# WHERE clause (without the keyword) for the row of $table whose $keycol is $key.
function KeyCrit($db, [string] $table, [string] $keycol, [string] $key) {
  $t = [int]$db.TableDefs.Item($table).Fields.Item($keycol).Type
  if ($t -eq 15) { return "[$keycol] = {guid $key}" }
  return "[$keycol] = $key"
}

function OpenRows($db, [string] $table, [string] $keycol, [string] $key, [int] $kind) {
  $db.OpenRecordset("SELECT * FROM [$table] WHERE " + (KeyCrit $db $table $keycol $key), $kind)   # 2 dynaset, 4 snapshot
}

function SetIndex($rs, [string] $index) {
  [void][System.__ComObject].InvokeMember('Index', [Reflection.BindingFlags]::SetProperty, $null, $rs, @($index))
}

# Every id of table-type recordset $rs scanned in index order, as text.
function ScanIds($rs, [string] $idcol, [string] $idtype) {
  $ids = New-Object System.Collections.ArrayList
  $fld = $rs.Fields.Item($idcol)
  while (-not $rs.EOF) { [void]$ids.Add((RenderField $fld $idtype)); $rs.MoveNext() }
  , $ids
}

# $groups: array of string arrays (rows with equal keys). Compares the scan $act with them,
# minus the rows in $gone, ignoring scan rows not in the list. $exact: ties in the listed order.
function CompareOrder($act, $groups, [bool] $exact, $gone, [string] $table) {
  $known = @{}
  $eg = New-Object System.Collections.ArrayList
  foreach ($g in $groups) {
    $m = @($g | Where-Object { -not $gone.ContainsKey("$table|$_") })
    if ($m.Count -gt 0) { [void]$eg.Add($m); foreach ($x in $m) { $known[$x] = $true } }
  }
  $a = @($act | Where-Object { $known.ContainsKey($_) })
  if ($a.Count -ne $known.Count) { return "scan lists $($a.Count) of the $($known.Count) expected rows" }
  $pos = 0
  for ($gi = 0; $gi -lt $eg.Count; $gi++) {
    $m = $eg[$gi]
    $slice = @($a[$pos..($pos + $m.Count - 1)])
    if ($exact) { $x = $slice -join ','; $y = $m -join ',' }
    else { $x = (@($slice | Sort-Object) -join ','); $y = (@($m | Sort-Object) -join ',') }
    if ($x -cne $y) { return "group $gi (position $pos): scan $x, expected $y" }
    $pos += $m.Count
  }
  return 'ok'
}

# Runs the lines against $db: value, count, absent, order, seek (autonext is done by Autonext).
# $gone: "table|id" of rows Access deleted; $delta: table -> rows added minus deleted by Access;
# $exact: ties of order lines in pointer order. Returns @{ n = kind -> @(ok, total); mismatches }.
function RunChecks($db, $lines, $gone, $delta, [bool] $exact) {
  $n = @{ CHECK = @(0, 0); ORDER = @(0, 0); SEEK = @(0, 0) }
  $mm = New-Object System.Collections.ArrayList
  $seekRs = @{}
  $row = $null; $rowKey = ''
  foreach ($l in $lines) {
    $f = $l.Split($TAB)
    $kind = $f[0]; $table = $f[1]; $keycol = $f[2]; $key = $f[3]; $col = $f[4]; $type = $f[5]; $exp = $f[6]
    $group = switch ($kind) { 'order' { 'ORDER' } 'seek' { 'SEEK' } default { 'CHECK' } }
    if ($kind -eq 'value' -and $gone.ContainsKey("$table|$key")) { $kind = 'absent' }
    if ($kind -eq 'count' -and $delta.ContainsKey($table)) { $exp = [string]([int]$exp + $delta[$table]) }
    $got = ''
    $good = $false
    try {
      switch ($kind) {
        'value' {
          if ($rowKey -ne "$table|$keycol|$key") {
            CloseRs $row
            $row = OpenRows $db $table $keycol $key 4
            $rowKey = "$table|$keycol|$key"
          }
          if ($row.EOF) { $got = 'NOROW' } else { $got = RenderField $row.Fields.Item($col) $type }
        }
        'count' {
          $rs = $db.OpenRecordset("SELECT COUNT(*) FROM [$table]", 4)
          $got = [string]$rs.Fields.Item(0).Value
          CloseRs $rs
        }
        'absent' {
          $rs = OpenRows $db $table $keycol $key 4
          if ($rs.EOF) { $got = '-' } else { $got = 'PRESENT' }
          CloseRs $rs
          $exp = '-'
        }
        'order' {
          $rs = $db.OpenRecordset($table, 1)                                  # dbOpenTable
          SetIndex $rs $col
          $act = ScanIds $rs $keycol $type
          CloseRs $rs
          $groups = @()
          if ($exp -ne '-') { foreach ($g in $exp.Split(';')) { $groups += , ($g.Split(',')) } }
          $got = CompareOrder $act $groups $exact $gone $table
          $exp = 'ok'
        }
        'seek' {
          $sk = "$table|$col"
          if (-not $seekRs.ContainsKey($sk)) {
            $rs = $db.OpenRecordset($table, 1)
            SetIndex $rs $col
            $seekRs[$sk] = $rs
          }
          $rs = $seekRs[$sk]
          $found = $false
          foreach ($alt in 0, 1) {                                          # a GUID key: '{guid {..}}', else '{..}'
            if ($alt -eq 1 -and -not $exp.Contains('Guid:')) { break }
            try {
              $sargs = @('=') + @($exp.Split('|') | ForEach-Object { KeyValue $_ ($alt -eq 1) })
              [void][System.__ComObject].InvokeMember('Seek', [Reflection.BindingFlags]::InvokeMethod, $null, $rs, $sargs)
              if (-not $rs.NoMatch) { $found = $true; break }
            } catch { if ($alt -eq 1 -or -not $exp.Contains('Guid:')) { throw } }
          }
          $want = -not $gone.ContainsKey("$table|$key")
          if (-not $found) { $got = 'NOMATCH' }
          else { $got = 'FOUND ' + (RenderField $rs.Fields.Item($keycol) $type) }
          $exp = if ($want) { "FOUND $key" } else { 'NOMATCH' }
        }
        default { $got = 'UNKNOWN KIND' }
      }
      $good = Same $exp $got
    } catch { $got = 'ERROR ' + $_.Exception.Message }
    $n[$group][1]++
    if ($good) { $n[$group][0]++ } else {
      $shown = if ($got.Length -gt 300) { $got.Substring(0, 300) + '...' } else { $got }
      $head = $l.Substring(0, [Math]::Min(120, $l.Length))
      [void]$mm.Add('MISMATCH ' + $head + ' got=' + $shown)
    }
  }
  CloseRs $row
  foreach ($r in $seekRs.Values) { CloseRs $r }
  @{ n = $n; mismatches = $mm }
}

# A value for field $f of the probe or mutation row number $p (all different).
function FieldValue($f, [int] $p) {
  switch ($f.Type) {
    1 { return ($p % 2 -eq 0) }
    2 { return [byte]($p % 256) }
    3 { return [int16]($p % 30000 - 15000) }
    4 { return [int](5000000 + $p) }
    5 { return [decimal](50000 + $p) + [decimal]0.25 }
    { $_ -in 6, 7 } { return [double]($rnd.NextDouble() * 2000 - 1000) }
    8 { return ([DateTime]'2040-01-01').AddMinutes($p) }
    10 { return "m$p" }
    default { return $null }
  }
}

# AddNew on $table through Access: the AutoNumber it gets, then the row is deleted.
function Autonext($db, [string] $line) {
  $f = $line.Split($TAB)
  $table = $f[1]; $idcol = $f[2]; $exp = $f[6]
  $rs = $null
  try {
    $rs = $db.OpenRecordset($table, 1)
    $rs.AddNew()
    foreach ($fld in $rs.Fields) {
      if ($fld.Attributes -band 16) { continue }
      $v = FieldValue $fld ($rnd.Next(1, 1000000))
      if ($null -ne $v) { SetF $rs $fld.Name $v }
    }
    $rs.Update()
    $rs.Bookmark = $rs.LastModified
    $got = [string]$rs.Fields.Item($idcol).Value
    $rs.Delete()
    CloseRs $rs; $rs = $null
    if ($got -eq $exp) { return "AUTONEXT ok $table $got" }
    return "AUTONEXT FAIL $table got=$got expected=$exp"
  } catch { return "AUTONEXT FAIL $table $($_.Exception.Message)" } finally { CloseRs $rs }
}

# 500 inserts with random valid keys, then 200 random rows deleted, in $table
# (id column $idcol). Fills $gone with the ids of the deleted rows.
function Mutate($db, [string] $table, [string] $idcol, [int] $ins, [int] $del, $gone) {
  $r = @{ inserted = 0; deleted = 0; error = 'none' }
  $rs = $null
  try {
    $rs = $db.OpenRecordset($table, 1)
    $fields = @(foreach ($f in $rs.Fields) { if (-not ($f.Attributes -band 16)) { $f } })
    $perm = @(1..$ins | Sort-Object { $rnd.Next() })
    foreach ($p in $perm) {
      $rs.AddNew()
      foreach ($f in $fields) {
        $v = FieldValue $f $p
        if ($null -ne $v) { SetF $rs $f.Name $v }
      }
      try { $rs.Update() } catch { $r.error = "insert $p " + $_.Exception.Message; try { $rs.CancelUpdate() } catch {}; break }
      $r.inserted++
    }
    CloseRs $rs; $rs = $null
    $rs = $db.OpenRecordset("SELECT [$idcol] FROM [$table]", 4)
    $all = New-Object System.Collections.ArrayList
    while (-not $rs.EOF) { [void]$all.Add([string]$rs.Fields.Item(0).Value); $rs.MoveNext() }
    CloseRs $rs; $rs = $null
    $pick = @($all | Sort-Object { $rnd.Next() } | Select-Object -First $del)
    $db.Execute("DELETE FROM [$table] WHERE [$idcol] IN (" + ($pick -join ',') + ')', 128)
    $r.deleted = $db.RecordsAffected
    foreach ($k in $pick) { $gone["$table|$k"] = $true }
  } catch { $r.error = $_.Exception.Message }
  CloseRs $rs
  $r
}

# Each index of $table as the index-order scan lists it, against a copy of the table sorted in
# PowerShell (nulls first ascending, last descending; ties as sets). Returns problem texts.
function OrderDerived($db, [string] $table, [string] $idcol) {
  $problems = New-Object System.Collections.ArrayList
  $td = $db.TableDefs.Item($table)
  $names = @(foreach ($f in $td.Fields) { $f.Name })
  $rs = $db.OpenRecordset("SELECT * FROM [$table]", 4)
  $rows = New-Object System.Collections.ArrayList
  while (-not $rs.EOF) {
    $v = New-Object object[] $names.Count
    for ($j = 0; $j -lt $names.Count; $j++) {
      $x = $rs.Fields.Item($j).Value
      if ($x -is [DBNull]) { $x = $null }
      $v[$j] = $x
    }
    [void]$rows.Add([pscustomobject]@{ Id = [string]$v[[Array]::IndexOf($names, $idcol)]; V = $v })
    $rs.MoveNext()
  }
  CloseRs $rs
  $idtype = if ($td.Fields.Item($idcol).Type -eq 15) { 'Guid' } else { 'Long' }
  foreach ($ix in $td.Indexes) {
    if ($ix.Foreign) { continue }
    $cols = @(foreach ($f in $ix.Fields) { @{ pos = [Array]::IndexOf($names, $f.Name); desc = [bool]($f.Attributes -band 1) } })
    $set = $rows
    if ($ix.IgnoreNulls) { $set = @($rows | Where-Object { $r = $_; @($cols | Where-Object { $null -ne $r.V[$_.pos] }).Count -gt 0 }) }
    $props = @(foreach ($c in $cols) { @{ Expression = [scriptblock]::Create('$_.V[' + $c.pos + ']'); Descending = $c.desc } })
    $sorted = @($set | Sort-Object -Property $props)
    $groups = @()
    $cur = $null; $prev = $null
    foreach ($r in $sorted) {
      $tie = $false
      if ($null -ne $prev) {
        $tie = $true
        foreach ($c in $cols) { if ($prev.V[$c.pos] -ne $r.V[$c.pos] -or ($null -eq $prev.V[$c.pos]) -ne ($null -eq $r.V[$c.pos])) { $tie = $false; break } }
      }
      if (-not $tie) { $cur = New-Object System.Collections.ArrayList; $groups += , $cur }
      [void]$cur.Add($r.Id)
      $prev = $r
    }
    $rs = $db.OpenRecordset($table, 1)
    SetIndex $rs $ix.Name
    $act = ScanIds $rs $idcol $idtype
    CloseRs $rs
    $res = CompareOrder $act $groups $false @{} $table
    if ($res -ne 'ok') { [void]$problems.Add("ORDER_MUT FAIL $table $($ix.Name) $res") }
    elseif ($act.Count -ne $set.Count) { [void]$problems.Add("ORDER_MUT FAIL $table $($ix.Name) scan has $($act.Count) rows, table $($set.Count)") }
  }
  $problems.ToArray()
}

function Report($prefix, $res, [ref] $ok) {
  foreach ($k in 'CHECK', 'ORDER', 'SEEK') {
    $a = $res.n[$k]
    $label = if ($prefix -eq '') { $k } else { "${k}_$prefix" }
    "$label $($a[0])/$($a[1])"
    if ($a[0] -ne $a[1]) { $ok.Value = $false }
  }
  $res.mismatches
}

$failed = 0
$sums = @{}
$sumFile = Join-Path $Dir 'sha256.txt'
if (Test-Path -LiteralPath $sumFile) {
  foreach ($l in Get-Content -LiteralPath $sumFile) {
    if ($l -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') { $sums[$Matches[2].Trim()] = $Matches[1].ToLower() }
  }
}
$files = @(Get-ChildItem -LiteralPath $Dir -File | Where-Object { $_.Extension -in '.mdb', '.accdb' } | Sort-Object Name)
$ran = 0
foreach ($src in $files) {
  $name = $src.Name
  $tsv = $src.FullName + '.values.tsv'
  if (-not (Test-Path -LiteralPath $tsv)) { "SKIP $name (no .values.tsv)"; continue }
  $ran++
  $ok = $true
  "FILE $name"
  Log "$name start"
  $db = $null
  try {
    $hash = (Get-FileHash $src.FullName -Algorithm SHA256).Hash.ToLower()
    "SHA256_IN $hash"
    if (-not $sums.ContainsKey($name)) { 'SHA256_MATCH none (no sha256.txt entry)' }
    elseif ($sums[$name] -eq $hash) { 'SHA256_MATCH ok' }
    else { 'SHA256_MATCH FAIL (sha256.txt has ' + $sums[$name] + ')'; $ok = $false }

    $lines = @([IO.File]::ReadAllLines($tsv, [Text.Encoding]::UTF8) | Select-Object -Skip 1 | Where-Object { $_ })
    $checks = @($lines | Where-Object { -not $_.StartsWith('autonext' + $TAB) })
    $autos = @($lines | Where-Object { $_.StartsWith('autonext' + $TAB) })

    $local = Join-Path $work $name
    Copy-Item $src.FullName $local -Force
    Set-ItemProperty $local -Name IsReadOnly -Value $false
    $db = $dbe.OpenDatabase($local, $true, $false)                        # exclusive, read-write

    $gone = @{}; $delta = @{}
    Log "$name checks"
    $c = RunChecks $db $checks $gone $delta $true
    Report '' $c ([ref]$ok)

    Log "$name autonext"
    foreach ($a in $autos) { $r = Autonext $db $a; $r; if ($r -notlike 'AUTONEXT ok*') { $ok = $false } }
    if (-not $autos) { 'AUTONEXT none' }

    Log "$name mutate"
    $total = @{ inserted = 0; deleted = 0 }
    foreach ($t in @(@('k_auto', 'id'), @('k_wide', 'k'))) {
      $m = Mutate $db $t[0] $t[1] 500 200 $gone
      "MUTATE $($t[0]) inserted=$($m.inserted) deleted=$($m.deleted) error=$($m.error)"
      if ($m.error -ne 'none' -or $m.inserted -ne 500 -or $m.deleted -ne 200) { $ok = $false }
      $delta[$t[0]] = $m.inserted - $m.deleted
      Log "$name mutated $($t[0])"
    }
    $bad = @()
    foreach ($t in @(@('k_auto', 'id'), @('k_wide', 'k'))) { $bad += @(OrderDerived $db $t[0] $t[1]) }
    if ($bad.Count -eq 0) { 'ORDER_MUT ok' } else { $bad; $ok = $false }
    $db.Close(); Release $db; $db = $null

    $mdir = Join-Path $Dir 'mutated'
    New-Item -ItemType Directory $mdir -Force | Out-Null
    Copy-Item $local (Join-Path $mdir $name) -Force
    'SHA256_MUTATED ' + (Get-FileHash $local -Algorithm SHA256).Hash.ToLower()

    Log "$name compact"
    $compact = Join-Path $work ('c_' + $name)
    try {
      $dbe.CompactDatabase($local, $compact)
      $db = $dbe.OpenDatabase($compact, $false, $true)
      'COMPACT ok'
      $c = RunChecks $db $checks $gone $delta $false
      Report 'COMPACT' $c ([ref]$ok)
      $db.Close(); Release $db; $db = $null
    } catch { 'COMPACT FAIL ' + $_.Exception.Message; $ok = $false }
  } catch {
    'ERROR ' + $_.Exception.Message
    $ok = $false
  } finally {
    if ($db) { try { $db.Close() } catch {}; Release $db }
  }
  if ($ok) { 'RESULT PASS' } else { 'RESULT FAIL'; $failed++ }
  Log "$name done $(if ($ok) { 'PASS' } else { 'FAIL' })"
}
if ($ran -eq 0) { 'ERROR no .mdb/.accdb with a .values.tsv in ' + $Dir; $failed++ }
Release $dbe
Log 'end'
exit ([int]($failed -gt 0))
