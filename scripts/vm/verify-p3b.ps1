# Oracle check for P3b text-keyed writes (docs/write-plan-p3b.md, bead T8): for every
# .mdb/.accdb in -Dir that has a <file>.values.tsv (written by the ignored test
# emit_p3b_vm_outputs into target/vm-p3b/), opens a copy through DAO and
#   1. CHECK: every value / count / absent line of the .tsv,
#      ORDER: the scan of each non-Text index (table-type recordset, .Index, MoveFirst to EOF)
#      against the order the .tsv lists,
#      SEEK: seeks every key of every unique index, Text parts included (Access encodes the
#      search value itself, so a hit proves its bytes equal our entry's); the row found has
#      the id,
#   2. TEXTORDER: for each `textorder` line, the .Index scan of that index against Access's
#      own ORDER BY of the same columns. The ORDER BY sorts an expression ([col] & '', so
#      that no index can serve it). Rows Access considers equal may come in any order in
#      both lists: a GROUP BY of the same expressions, which Access evaluates with its own
#      collation, gives the sizes of the runs of equal rows, and each run is compared as a
#      set. Our encoder takes no part in the decision.
#   3. MUTATE: inserts the `mutins` rows through DAO (rules: the test, fn mutins_row, and
#      MutRow below), then deletes 200 random rows of each table it inserted into;
#      MUTVAL checks each inserted value reads back unchanged, TEXTORDER_MUT repeats the
#      text orders on the mutated file (Access reading our trees with its own changes in
#      them),
#   4. copies the mutated file to <Dir>\mutated\ (for fsck on the Mac: the test
#      check_p3b_vm_returns), compacts it (the compacted copy goes to <Dir>\compacted\)
#      and runs CHECK, ORDER, SEEK, TEXTORDER_COMPACT and MUTVAL_COMPACT again (ties of
#      ORDER compare as sets; rows the mutation deleted are skipped; rows it added are
#      ignored in the ORDER scans).
# Run from the Mac:
#   scripts/vm/vmrun.sh scripts/vm/verify-p3b.ps1 -Dir 'Z:\...\vm-p3b'
# Output per file: FILE, SHA256_IN, SHA256_MATCH, CHECK n/m, ORDER n/m, SEEK n/m,
# TEXTORDER n/m, MUTATE, MUTVAL n/m, TEXTORDER_MUT n/m, SHA256_MUTATED, COMPACT,
# CHECK_COMPACT, ORDER_COMPACT, SEEK_COMPACT, TEXTORDER_COMPACT, MUTVAL_COMPACT,
# SHA256_COMPACTED, RESULT PASS|FAIL, MISMATCH lines.
# <Dir>\progress.log gets one line per file per phase (prlctl shows output only
# at exit). Exit code 1 if any file FAILs. The .tsv format is documented by the
# test. This file is ASCII: PowerShell 5.1 reads a BOM-less script in the ANSI code page.
param([Parameter(Mandatory)] [string] $Dir, [string] $Only = '')   # -Only: one file name
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = 'C:\jetdb-vm\p3bverify'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work -Force | Out-Null
$progress = Join-Path $Dir 'progress.log'
function Log([string] $m) { Add-Content $progress "$(Get-Date -Format 'HH:mm:ss') $m" }
Log 'start'
# prlctl returns output only at exit: keep a copy in -Dir in case the host side dies.
Start-Transcript -Path (Join-Path $Dir 'transcript.log') -Force | Out-Null
$rnd = New-Object System.Random
$inv = [Globalization.CultureInfo]::InvariantCulture
$dbe = New-Object -ComObject DAO.DBEngine.120
$TAB = [char]9
$IdColumnOf = @{ t_text = 'id'; t_sweep = 'seq' }                # identity column of the mutated tables (not $IDCOL: PowerShell names ignore case, and the parameter $idcol would hide it)
$MUTDEL = 200                                               # random deletes per mutated table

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

# The text of an escaped .tsv value (the inverse of Esc).
function Unesc([string] $s) {
  # Char overloads and ordinal compares throughout: .NET Framework's IndexOf(string) and
  # PowerShell's -ceq are culture-sensitive (':' + a combining mark is one text element there).
  if ($s.IndexOf([char]92) -lt 0) { return $s }
  $sb = New-Object System.Text.StringBuilder
  for ($i = 0; $i -lt $s.Length; $i++) {
    $c = $s[$i]
    if ($c -ceq [char]92 -and $i + 1 -lt $s.Length) {
      $i++
      switch -CaseSensitive ($s[$i]) {
        't' { [void]$sb.Append([char]9) }
        'n' { [void]$sb.Append([char]10) }
        'r' { [void]$sb.Append([char]13) }
        default { [void]$sb.Append($s[$i]) }
      }
    } else { [void]$sb.Append($c) }
  }
  return $sb.ToString()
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

# Only Single and Double compare with a tolerance: a Text value may start with '~'.
function Same([string] $exp, [string] $got, [string] $type) {
  if (($type -in 'Single', 'Double') -and $exp.StartsWith('~') -and $got.StartsWith('~')) {
    $e = [double]::Parse($exp.Substring(1), $inv)
    $g = [double]::Parse($got.Substring(1), $inv)
    return ([Math]::Abs($e - $g) -le 1e-6 * [Math]::Max(1.0, [Math]::Abs($e)))
  }
  return [string]::Equals($exp, $got, [StringComparison]::Ordinal)
}

# A key part "Type:text" of a seek line as the value DAO's Seek takes.
function KeyValue([string] $part, [bool] $bare) {
  $i = $part.IndexOf([char]58)
  $type = $part.Substring(0, $i); $t = $part.Substring($i + 1)
  switch ($type) {
    'Bool' { return ($t -eq 'True') }
    'Byte' { return [byte]::Parse($t, $inv) }
    'Int' { return [int16]::Parse($t, $inv) }
    'Long' { return [int]::Parse($t, $inv) }
    'Text' { return [string](Unesc $t) }
    # .NET Framework parses "-0" as +0, and -0.0 has its own index key: Seek(+0) misses it.
    'Single' { if ($t.TrimStart('~') -eq '-0') { return [BitConverter]::ToSingle([BitConverter]::GetBytes([int]::MinValue), 0) }; return [single]::Parse($t.TrimStart('~'), $inv) }
    'Double' { if ($t.TrimStart('~') -eq '-0') { return [BitConverter]::Int64BitsToDouble([long]::MinValue) }; return [double]::Parse($t.TrimStart('~'), $inv) }
    # Seek given a decimal or a CurrencyWrapper lands on the wrong row (probe 2026-12-11); a double works.
    'Currency' {
      $d = [decimal]::Parse($t, $inv)
      if ($d -lt [decimal]-922337203685477) { $script:seekOp = '<='; return [double]-922337203685477 }
      if ($d -gt [decimal]922337203685477) { $script:seekOp = '>='; return [double]922337203685477 }
      return [double]$d
    }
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

# Runs the lines against $db: value, count, absent, order, seek.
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
              $script:seekOp = '='
              $parts = @($exp.Split('|') | ForEach-Object { KeyValue $_ ($alt -eq 1) })
              $sargs = @($script:seekOp) + $parts
              [void][System.__ComObject].InvokeMember('Seek', [Reflection.BindingFlags]::InvokeMethod, $null, $rs, $sargs)
              if (-not $rs.NoMatch) { $found = $true; break }
            } catch { if ($alt -eq 1 -or -not $exp.Contains('Guid:')) { throw } }
          }
          $want = -not $gone.ContainsKey("$table|$key")
          if ($found) { $got = 'FOUND ' + (RenderField $rs.Fields.Item($keycol) $type) }
          # A '<=' / '>=' seek lands on the nearest other key once the row is gone.
          if (-not $found -or ($script:seekOp -ne '=' -and $got -ne "FOUND $key")) { $got = 'NOMATCH' }
          $exp = if ($want) { "FOUND $key" } else { 'NOMATCH' }
        }
        default { $got = 'UNKNOWN KIND' }
      }
      $good = Same $exp $got $type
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

# The expression Access sorts and groups $name of $table by: text and numbers are wrapped so
# that no index can serve the ORDER BY (the check would then read our index twice).
function SortExpr($td, [string] $name) {
  $t = [int]$td.Fields.Item($name).Type
  if ($t -eq 10) { return "[$name] & ''" }
  if ($t -in 2, 3, 4, 5, 6, 7) { return "[$name] + 0" }
  return "[$name]"
}

# The ids of recordset $rs as text, in the order it is read (no per-row rendering: ids are Long).
function ScanLong($rs, [string] $idcol) {
  $ids = New-Object System.Collections.ArrayList
  $fld = $rs.Fields.Item($idcol)
  while (-not $rs.EOF) { [void]$ids.Add([string]$fld.Value); $rs.MoveNext() }
  , $ids
}

# One `textorder` line: the scan of the index through a table-type recordset against Access's
# ORDER BY of the same columns. Returns 'ok' or what differs.
function TextOrder($db, [string] $table, [string] $idcol, [string] $index, [string] $cols) {
  $td = $db.TableDefs.Item($table)
  $ignoreNulls = [bool]$td.Indexes.Item($index).IgnoreNulls
  $names = New-Object System.Collections.ArrayList
  $exprs = New-Object System.Collections.ArrayList
  $orders = New-Object System.Collections.ArrayList
  foreach ($c in $cols.Split(',')) {
    $desc = $c.EndsWith(' DESC')
    $name = if ($desc) { $c.Substring(0, $c.Length - 5) } else { $c }
    $e = SortExpr $td $name
    [void]$names.Add($name); [void]$exprs.Add($e)
    [void]$orders.Add($(if ($desc) { "$e DESC" } else { $e }))
  }
  $where = ''
  if ($ignoreNulls) { $where = ' WHERE ' + ((@($names | ForEach-Object { "[$_] IS NOT NULL" })) -join ' AND ') }
  $orderBy = ' ORDER BY ' + ($orders -join ', ')

  $rs = $db.OpenRecordset($table, 1)
  SetIndex $rs $index
  $scan = ScanLong $rs $idcol
  CloseRs $rs

  $rs = $db.OpenRecordset("SELECT [$idcol] FROM [$table]$where$orderBy", 4)
  $byOrder = ScanLong $rs $idcol
  CloseRs $rs

  # Sizes of the runs of equal keys, in order (GROUP BY uses Access's own equality).
  $sizes = $null
  $sel = (@(for ($i = 0; $i -lt $exprs.Count; $i++) { $exprs[$i] + " AS k$i" }) -join ', ')
  $grp = ' GROUP BY ' + ($exprs -join ', ')
  $aliasOrder = ' ORDER BY ' + ((@(for ($i = 0; $i -lt $exprs.Count; $i++) { "k$i" + $(if ($orders[$i].EndsWith(' DESC')) { ' DESC' } else { '' }) })) -join ', ')
  foreach ($variant in @("SELECT $sel, COUNT(*) AS c FROM [$table]$where$grp$orderBy",
                         "SELECT $sel, COUNT(*) AS c FROM [$table]$where$grp$aliasOrder")) {
    try {
      $rs = $db.OpenRecordset($variant, 4)
      $sizes = New-Object System.Collections.ArrayList
      $cf = $rs.Fields.Item('c')
      while (-not $rs.EOF) { [void]$sizes.Add([int]$cf.Value); $rs.MoveNext() }
      CloseRs $rs
      break
    } catch { $sizes = $null; CloseRs $rs }
  }
  if ($null -eq $sizes) { return 'ERROR the GROUP BY query failed' }
  $total = 0
  foreach ($s in $sizes) { $total += $s }
  if ($scan.Count -ne $byOrder.Count -or $total -ne $byOrder.Count) {
    return "row counts: index scan $($scan.Count), ORDER BY $($byOrder.Count), GROUP BY $total"
  }
  $pos = 0
  for ($gi = 0; $gi -lt $sizes.Count; $gi++) {
    $c = $sizes[$gi]
    if ($c -eq 1) {
      if ($scan[$pos] -cne $byOrder[$pos]) { return "run $gi (position ${pos}): scan $($scan[$pos]), ORDER BY $($byOrder[$pos])" }
    } else {
      $x = (@($scan.GetRange($pos, $c) | Sort-Object { [int64]$_ }) -join ',')
      $y = (@($byOrder.GetRange($pos, $c) | Sort-Object { [int64]$_ }) -join ',')
      if ($x -cne $y) { return "run $gi of $c rows (position ${pos}): scan $x, ORDER BY $y" }
    }
    $pos += $c
  }
  return 'ok'
}

# All textorder lines: @{ n = @(ok, total); mismatches }.
function RunTextOrders($db, $lines) {
  $n = @(0, 0)
  $mm = New-Object System.Collections.ArrayList
  foreach ($l in $lines) {
    $f = $l.Split($TAB)
    $n[1]++
    try { $r = TextOrder $db $f[1] $f[2] $f[4] $f[6] } catch { $r = 'ERROR ' + $_.Exception.Message }
    if ($r -eq 'ok') { $n[0]++ } else {
      $shown = if ($r.Length -gt 300) { $r.Substring(0, 300) + '...' } else { $r }
      [void]$mm.Add("MISMATCH textorder $($f[1]) $($f[4]) ($($f[6])): $shown")
    }
  }
  @{ n = $n; mismatches = $mm }
}

# The columns of the row a `mutins` line makes (rules: the test, fn mutins_row).
function MutRow([string] $table, [string] $col, [string] $v, [int] $id, [int] $pos) {
  $row = [ordered]@{}
  if ($table -eq 't_text') {
    $own = "mut$id"
    $s = if ($col -eq 's') { $v } else { $own }
    $su = if ($col -eq 'su') { $v } else { $s }
    $tc = if ($col -eq 'tc') { $v } else { $s }
    $row['id'] = [int]$id
    $row['s'] = [string]$s
    $row['n'] = [int]($pos % 40)
    $row['su'] = [string]$su
    if ($col -eq 's' -or $col -eq 't') { $row['t'] = [string]$v }
    $row['tc'] = [string]$tc
  } elseif ($table -eq 't_sweep') {
    $row['seq'] = [int]$id
    $row['fam'] = 'mut'
    $row['s'] = [string]$v
  } else { throw "no mutins row for $table" }
  return , $row
}

# Inserts the rows of the mutins lines $muts (table, column, value), in random order, then
# deletes $MUTDEL random rows of each table. Fills $gone; $added gets @{table; id; col; value}.
function MutateText($db, $muts, $gone, $added) {
  $r = @{ inserted = 0; deleted = 0; error = 'none'; delta = @{}; lines = New-Object System.Collections.ArrayList }
  foreach ($table in @($muts | ForEach-Object { $_.table } | Select-Object -Unique)) {
    $idcol = $IdColumnOf[$table]
    $mine = @($muts | Where-Object { $_.table -eq $table })
    $rs = $null
    $ins = 0; $del = 0
    try {
      $rs = $db.OpenRecordset("SELECT MAX([$idcol]) FROM [$table]", 4)
      $max = [int]$rs.Fields.Item(0).Value
      CloseRs $rs; $rs = $null
      $rs = $db.OpenRecordset($table, 1)
      foreach ($p in @(0..($mine.Count - 1) | Sort-Object { $rnd.Next() })) {
        $m = $mine[$p]
        $id = $max + 1 + $p
        $row = MutRow $table $m.col $m.value $id $p
        $rs.AddNew()
        foreach ($k in $row.Keys) { SetF $rs $k $row[$k] }
        try { $rs.Update() } catch {
          $r.error = "insert $table $($m.col) id $id " + $_.Exception.Message
          try { $rs.CancelUpdate() } catch {}
          break
        }
        [void]$added.Add(@{ table = $table; id = $id; col = $m.col; value = $m.value })
        $ins++
      }
      CloseRs $rs; $rs = $null
      $rs = $db.OpenRecordset("SELECT [$idcol] FROM [$table]", 4)
      $all = New-Object System.Collections.ArrayList
      while (-not $rs.EOF) { [void]$all.Add([string]$rs.Fields.Item(0).Value); $rs.MoveNext() }
      CloseRs $rs; $rs = $null
      $pick = @($all | Sort-Object { $rnd.Next() } | Select-Object -First $MUTDEL)
      $db.Execute("DELETE FROM [$table] WHERE [$idcol] IN (" + ($pick -join ',') + ')', 128)
      $del = $db.RecordsAffected
      foreach ($k in $pick) { $gone["$table|$k"] = $true }
    } catch { $r.error = $_.Exception.Message }
    CloseRs $rs
    $r.inserted += $ins; $r.deleted += $del
    $r.delta[$table] = $ins - $del
    [void]$r.lines.Add("MUTATE $table inserted=$ins of $($mine.Count) deleted=$del")
    Log "mutated $table"
  }
  $r
}

# Each inserted value read back through DAO (ordinal compare); rows the mutation deleted are skipped.
function MutVal($db, $added, $gone) {
  $ok = 0; $total = 0
  $mm = New-Object System.Collections.ArrayList
  foreach ($a in $added) {
    if ($gone.ContainsKey("$($a.table)|$($a.id)")) { continue }
    $total++
    $rs = $null
    try {
      $rs = $db.OpenRecordset("SELECT [$($a.col)] FROM [$($a.table)] WHERE [$($IdColumnOf[$a.table])] = $($a.id)", 4)
      if ($rs.EOF) { $got = 'NOROW' } else { $got = [string]$rs.Fields.Item(0).Value }
      if ([string]::Equals($got, $a.value, [StringComparison]::Ordinal)) { $ok++ }
      else { [void]$mm.Add("MISMATCH mutval $($a.table) id $($a.id) $($a.col) got=" + (Esc $got) + ' expected=' + (Esc $a.value)) }
    } catch { [void]$mm.Add("MISMATCH mutval $($a.table) id $($a.id) ERROR " + $_.Exception.Message) }
    CloseRs $rs
  }
  @{ n = @($ok, $total); mismatches = $mm }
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

# One counted phase (TEXTORDER, MUTVAL ...): the label with ok/total, then its mismatches.
function ReportN([string] $label, $res, [ref] $ok) {
  "$label $($res.n[0])/$($res.n[1])"
  if ($res.n[0] -ne $res.n[1]) { $ok.Value = $false }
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
$files = @(Get-ChildItem -LiteralPath $Dir -File | Where-Object { $_.Extension -in '.mdb', '.accdb' -and ($Only -eq '' -or $_.Name -eq $Only) } | Sort-Object Name)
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
    $checks = @($lines | Where-Object { $_.StartsWith('value' + $TAB) -or $_.StartsWith('count' + $TAB) -or $_.StartsWith('absent' + $TAB) -or $_.StartsWith('order' + $TAB) -or $_.StartsWith('seek' + $TAB) })
    $tolines = @($lines | Where-Object { $_.StartsWith('textorder' + $TAB) })
    $muts = @(foreach ($l in ($lines | Where-Object { $_.StartsWith('mutins' + $TAB) })) {
      $f = $l.Split($TAB)
      @{ table = $f[1]; col = $f[2]; value = (Unesc $f[6]) }
    })
    "LINES checks=$($checks.Count) textorder=$($tolines.Count) mutins=$($muts.Count)"

    $local = Join-Path $work $name
    Copy-Item $src.FullName $local -Force
    Set-ItemProperty $local -Name IsReadOnly -Value $false
    $db = $dbe.OpenDatabase($local, $true, $false)                        # exclusive, read-write

    $gone = @{}; $delta = @{}
    Log "$name checks"
    $c = RunChecks $db $checks $gone $delta $true
    Report '' $c ([ref]$ok)

    Log "$name textorder"
    ReportN 'TEXTORDER' (RunTextOrders $db $tolines) ([ref]$ok)

    Log "$name mutate"
    $added = New-Object System.Collections.ArrayList
    if ($muts.Count -gt 0) {
      $m = MutateText $db $muts $gone $added
      $m.lines
      if ($m.error -ne 'none' -or $m.inserted -ne $muts.Count) { "MUTATE FAIL error=$($m.error)"; $ok = $false }
      foreach ($k in $m.delta.Keys) { $delta[$k] = $m.delta[$k] }
      ReportN 'MUTVAL' (MutVal $db $added $gone) ([ref]$ok)
      Log "$name textorder after mutate"
      ReportN 'TEXTORDER_MUT' (RunTextOrders $db $tolines) ([ref]$ok)
    } else { 'MUTATE none' }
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
      Log "$name textorder after compact"
      ReportN 'TEXTORDER_COMPACT' (RunTextOrders $db $tolines) ([ref]$ok)
      if ($muts.Count -gt 0) { ReportN 'MUTVAL_COMPACT' (MutVal $db $added $gone) ([ref]$ok) }
      $db.Close(); Release $db; $db = $null
      $cdir = Join-Path $Dir 'compacted'
      New-Item -ItemType Directory $cdir -Force | Out-Null
      Copy-Item $compact (Join-Path $cdir $name) -Force
      'SHA256_COMPACTED ' + (Get-FileHash $compact -Algorithm SHA256).Hash.ToLower()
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
Stop-Transcript | Out-Null
exit ([int]($failed -gt 0))
