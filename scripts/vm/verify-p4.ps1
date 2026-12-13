# Oracle check for P4 DDL (docs/write-plan-p4.md, bead D7): for every .mdb/.accdb in -Dir that
# has a <file>.expect.tsv (written by the ignored test emit_p4_vm_outputs into target/vm-p4/),
# opens a COPY through DAO and checks what create_table / create_index wrote:
#   1. BASELINE: every table and query the base had (pre_table / pre_query lines) resolves
#      (TableDefs(n), QueryDefs(n)); OpenRecordset works on each pre-existing USER table (system and
#      linked tables are tried too, a failure there is only reported as INFO: Access may refuse
#      MSys* reads, a linked table needs its source); TableDefs.Count equals the census plus the
#      new tables, QueryDefs.Count the census. A census table TableDefs(n) does not find on the
#      output is a mismatch unless DAO does not find it on the unmodified base either (<file>.base,
#      written by the emitter; ACE complex-type tables MSysComplexType_* and f_*_Data are hidden
#      from TableDefs): those are reported as INFO hidden-on-base and left out of the count.
#   2. SCHEMA: each new table's Fields (Type, Size, Attributes) and Indexes (Primary, Unique,
#      IgnoreNulls, Required, fields in order with dbDescending) equal the expectation; the owner of
#      Containers("Tables").Documents(table) equals that of a pre-existing user table (meta
#      owner_ref; a base with no user table: that of Documents("MSysObjects"), reported as
#      OWNER_REF msysobjects). Attributes are compared with the mask 19 (fixed 1, variable 2,
#      auto-increment 16): dbUpdatableField and the like say nothing about the file. Size is not
#      compared for Memo / OLE. DateCreated is only reported (INFO CREATED).
#   3. ROWS: every `value` line (the row found by its key, each cell) and the row count of each
#      new table. Memo / OLE cells are `L<n>:<sha256>` (see the test).
#   4. SEEK: table-type recordset, .Index = the index, Seek of every key of the `seek` lines (the
#      row found is the right one; NoMatch is a mismatch) and of the `seekk` lines (plain index: a
#      row with the same key parts).
#   5. ORDER: for each `order` line the .Index scan against Access's own ORDER BY of the same
#      columns (as TEXTORDER of verify-p3b.ps1: expressions [col] & '' / [col] + 0, runs of equal
#      rows decided by a GROUP BY and compared as sets).
#   6. MUTATE (Access-side, on the copy): inserts 500 rows into n_all, deletes 200 random rows of
#      it, CREATE INDEX ix_vm ON n_all (c_long), ALTER TABLE n_all ADD COLUMN c_vm LONG, CREATE
#      TABLE z_vm (id COUNTER PRIMARY KEY, s TEXT(20)) + 3 rows, DROP TABLE n_empty; then SEEK
#      and ORDER of n_all again (SEEK_MUT, ORDER_MUT; the rows it added are sought too). The
#      mutated copy goes to <Dir>\mutated\ (for the test check_p4_vm_returns).
#   7. COMPACT: DBEngine.CompactDatabase of the mutated copy to <Dir>\compacted\, then BASELINE
#      (names starting ~ may be gone; extra MSys*/~ tables are tolerated), SCHEMA (with c_vm, ix_vm,
#      z_vm present and n_empty absent), ROWS (n_lval fully, n_all: the rows not deleted, and its
#      count), SEEK, ORDER again.
#   8. ACCESS_OPEN: on the output file itself (not the mutated one): Access.Application with
#      AutomationSecurity = 3 set BEFORE OpenCurrentDatabase, DoCmd.OpenTable "n_all", close, quit,
#      in a child process with a timeout (-OpenTimeoutSec, 900) as scripts/vm/open-access.ps1 does,
#      so a repair prompt reads as TIMEOUT. The report line records forcedisable=3.
# Run from the Mac (the orchestrator does):
#   scripts/vm/vmrun.sh scripts/vm/verify-p4.ps1 -Dir 'Z:\...\vm-p4'
# Output per file: FILE, SHA256_IN, SHA256_MATCH, LINES, BASELINE n/m, SCHEMA n/m, ROWS n/m,
# SEEK n/m, ORDER n/m, MUTATE, SEEK_MUT n/m, ORDER_MUT n/m, SHA256_MUTATED, COMPACT,
# BASELINE_COMPACT, SCHEMA_COMPACT, ROWS_COMPACT, SEEK_COMPACT, ORDER_COMPACT, SHA256_COMPACTED,
# ACCESS_OPEN, RESULT PASS|FAIL, MISMATCH lines. <Dir>\progress.log gets one line per file per
# phase, <Dir>\transcript.log a copy of the output (prlctl shows output only at exit). Exit code 1
# if any file FAILs. The .expect.tsv format is documented by the test (tests_vm.rs, section P4).
# This file is ASCII: PowerShell 5.1 reads a BOM-less script in the ANSI code page. Run it in
# 32-bit PowerShell 5.1 (Access 2010 and DAO.DBEngine.120 are 32-bit); vmrun.sh does.
param(
  [Parameter(Mandatory)] [string] $Dir,
  [string] $Only = '',                    # one output file name
  [int] $OpenTimeoutSec = 900
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = 'C:\jetdb-vm\p4verify'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work -Force | Out-Null
$progress = Join-Path $Dir 'progress.log'
function Log([string] $m) { Add-Content $progress "$(Get-Date -Format 'HH:mm:ss') $m" }
Log 'start'
Start-Transcript -Path (Join-Path $Dir 'transcript.log') -Force | Out-Null
$rnd = New-Object System.Random
$inv = [Globalization.CultureInfo]::InvariantCulture
$dbe = New-Object -ComObject DAO.DBEngine.120
$TAB = [char]9
$MUT_INSERTS = 500
$MUT_DELETES = 200
$sha = [Security.Cryptography.SHA256]::Create()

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

function Unesc([string] $s) {
  # Char overloads and ordinal compares: .NET Framework's IndexOf(string) and -ceq are culture-sensitive.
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

function HexSha([byte[]] $b) { [BitConverter]::ToString($sha.ComputeHash($b)).Replace('-', '').ToLower() }

# The text form of DAO field $fld of the expectation type $type (rules: the test, fns render / p4_cell).
function RenderField($fld, [string] $type) {
  $v = $fld.Value
  if ($null -eq $v -or $v -is [DBNull]) { return '\N' }
  switch ($type) {
    'Bool' { if ($v) { return 'True' } else { return 'False' } }
    { $_ -in 'Byte', 'Int', 'Long' } { return ([int64]$v).ToString($inv) }
    { $_ -in 'Single', 'Double' } { return '~' + ([double]$v).ToString('R', $inv) }
    'Currency' { return ([decimal]$v).ToString('0.####', $inv) }
    'Date' {
      $d = [DateTime]$v
      if ($d.TimeOfDay.Ticks -eq 0) { return $d.ToString('yyyy-MM-dd', $inv) }
      return $d.ToString('yyyy-MM-dd HH:mm:ss', $inv)
    }
    'Guid' {
      if ($v -is [byte[]]) { return (New-Object Guid (, $v)).ToString('B').ToUpper() }
      $g = ([string]$v).ToUpper()
      if ($g -match '^\{GUID (\{[0-9A-F-]{36}\})\}$') { $g = $Matches[1] }
      if (-not $g.StartsWith('{')) { $g = '{' + $g + '}' }
      return $g
    }
    'MemoH' { $s = [string]$v; return 'L' + $s.Length + ':' + (HexSha ([Text.Encoding]::UTF8.GetBytes($s))) }
    'OleH' { $b = [byte[]]$v; return 'L' + $b.Length + ':' + (HexSha $b) }
    default { return (Esc ([string]$v)) }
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

# A key part "Type:text" of a seek line as the value DAO's Seek takes (the P4 files only seek Long and Text).
function KeyValue([string] $part) {
  $i = $part.IndexOf([char]58)
  $type = $part.Substring(0, $i); $t = $part.Substring($i + 1)
  switch ($type) {
    'Long' { return [int]::Parse($t, $inv) }
    'Text' { return [string](Unesc $t) }
    default { throw "key of type $type" }
  }
}

function SetIndex($rs, [string] $index) {
  [void][System.__ComObject].InvokeMember('Index', [Reflection.BindingFlags]::SetProperty, $null, $rs, @($index))
}

function ScanLong($rs, [string] $idcol) {
  $ids = New-Object System.Collections.ArrayList
  $fld = $rs.Fields.Item($idcol)
  while (-not $rs.EOF) { [void]$ids.Add([string]$fld.Value); $rs.MoveNext() }
  , $ids
}

# The expression Access sorts and groups $name of $td by: text and numbers are wrapped so that no
# index can serve the ORDER BY (the check would then read our index twice).
function SortExpr($td, [string] $name) {
  $t = [int]$td.Fields.Item($name).Type
  if ($t -eq 10) { return "[$name] & ''" }
  if ($t -in 2, 3, 4, 5, 6, 7) { return "[$name] + 0" }
  return "[$name]"
}

# One `order` line: the scan of the index through a table-type recordset against Access's ORDER BY
# of the same columns. Returns 'ok' or what differs. (As TextOrder of verify-p3b.ps1.)
function OrderCheck($db, [string] $table, [string] $idcol, [string] $index, [string] $cols) {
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
    $rs = $null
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

# --- the expectation file ------------------------------------------------------------------

function ParseExpect([string] $path) {
  $E = @{
    meta = @{}
    pre = New-Object System.Collections.ArrayList
    preq = New-Object System.Collections.ArrayList
    tabs = [ordered]@{}
    vals = New-Object System.Collections.ArrayList
    seeklines = New-Object System.Collections.ArrayList
    orderlines = New-Object System.Collections.ArrayList
  }
  foreach ($l in [IO.File]::ReadAllLines($path, [Text.Encoding]::UTF8)) {
    if (-not $l) { continue }
    $f = $l.Split($TAB)
    switch -CaseSensitive ($f[0]) {
      'meta' { $E.meta[$f[1]] = (Unesc $f[2]) }
      'pre_table' { [void]$E.pre.Add(@{ name = (Unesc $f[1]); kind = $f[2] }) }
      'pre_query' { [void]$E.preq.Add((Unesc $f[1])) }
      'table' { $E.tabs[$f[1]] = @{ name = $f[1]; state = $f[2]; rows = [int]$f[3]; cols = (New-Object System.Collections.ArrayList); idx = (New-Object System.Collections.ArrayList) } }
      'column' { [void]$E.tabs[$f[1]].cols.Add(@{ name = $f[3]; type = $f[4]; dao = [int]$f[5]; size = [int]$f[6]; attr = [int]$f[7] }) }
      'index' { [void]$E.tabs[$f[1]].idx.Add(@{ name = $f[2]; primary = ($f[3] -eq '1'); unique = ($f[4] -eq '1'); ign = ($f[5] -eq '1'); req = ($f[6] -eq '1'); cols = $f[7] }) }
      'value' { [void]$E.vals.Add($f) }
      'seek' { [void]$E.seeklines.Add($f) }
      'seekk' { [void]$E.seeklines.Add($f) }
      'order' { [void]$E.orderlines.Add($f) }
      default { throw "unknown line kind $($f[0])" }
    }
  }
  $E
}

# --- phases ------------------------------------------------------------------------------------

# 1. BASELINE. $newNames: the tables Access must list besides the census; $tolerant (after
# compaction): a census name starting with ~ may be gone, extra MSys* / ~ tables are tolerated.
function RunBaseline($db, $E, $newNames, [bool] $tolerant, $hiddenOnBase) {
  $n = @(0, 0)
  $mm = New-Object System.Collections.ArrayList
  $info = New-Object System.Collections.ArrayList
  $known = @{}
  $resolved = 0
  foreach ($t in $E.pre) {
    $n[1]++
    $name = $t.name
    $known[$name.ToLower()] = $true
    try {
      [void]$db.TableDefs.Item($name)
      $resolved++
    } catch {
      if ($tolerant -and $name.StartsWith('~')) { $n[0]++; [void]$info.Add("INFO census table $name gone after compaction") }
      elseif ($hiddenOnBase.ContainsKey($name.ToLower())) { $n[0]++; [void]$info.Add("INFO census table $name hidden-on-base: TableDefs does not find it on the unmodified base either") }
      else { [void]$mm.Add("MISMATCH baseline TableDefs($name): " + $_.Exception.Message) }
      continue
    }
    $rs = $null
    try {
      $rs = $db.OpenRecordset("SELECT * FROM [$name]", 8)
      CloseRs $rs
      $n[0]++
    } catch {
      CloseRs $rs
      if ($t.kind -eq 'user') { [void]$mm.Add("MISMATCH baseline OpenRecordset($name): " + $_.Exception.Message) }
      else { $n[0]++; [void]$info.Add("INFO OpenRecordset($($t.kind) table $name): " + $_.Exception.Message) }
    }
  }
  $resolvedQ = 0
  foreach ($q in $E.preq) {
    $n[1]++
    try { [void]$db.QueryDefs.Item($q); $n[0]++; $resolvedQ++ } catch {
      if ($tolerant -and $q.StartsWith('~')) { $n[0]++ }
      else { [void]$mm.Add("MISMATCH baseline QueryDefs($q): " + $_.Exception.Message) }
    }
  }
  foreach ($nn in $newNames) { $known[$nn.ToLower()] = $true }
  $n[1]++
  $want = $resolved + $newNames.Count
  $got = [int]$db.TableDefs.Count
  $extra = New-Object System.Collections.ArrayList
  for ($i = 0; $i -lt $got; $i++) {
    $tn = [string]$db.TableDefs.Item($i).Name
    if (-not $known.ContainsKey($tn.ToLower())) { [void]$extra.Add($tn) }
  }
  if ($got -eq $want) { $n[0]++ }
  elseif ($tolerant -and @($extra | Where-Object { -not ($_.StartsWith('MSys') -or $_.StartsWith('~')) }).Count -eq 0) {
    $n[0]++; [void]$info.Add("INFO TableDefs.Count $got, expected $want, extras: " + ($extra -join ', '))
  } else { [void]$mm.Add("MISMATCH baseline TableDefs.Count $got, expected $want (census resolved $resolved + new $($newNames.Count)); extras not in the census: " + ($extra -join ', ')) }
  $n[1]++
  $gotQ = [int]$db.QueryDefs.Count
  if ($gotQ -eq $resolvedQ) { $n[0]++ }
  elseif ($tolerant) { $n[0]++; [void]$info.Add("INFO QueryDefs.Count $gotQ, census $resolvedQ") }
  else { [void]$mm.Add("MISMATCH baseline QueryDefs.Count $gotQ, expected $resolvedQ") }
  @{ n = $n; mismatches = $mm; info = $info }
}

function OwnerOf($db, [string] $doc) { [string]$db.Containers.Item('Tables').Documents.Item($doc).Owner }

# 2. SCHEMA of the tables in $tabs (expectation tables); $refOwner: the owner the new tables must have.
function RunSchema($db, $tabs, [string] $refOwner, [string] $created) {
  $n = @(0, 0)
  $mm = New-Object System.Collections.ArrayList
  $info = New-Object System.Collections.ArrayList
  $ok = { param($good, $msg) $n[1]++; if ($good) { $n[0]++ } else { [void]$mm.Add('MISMATCH schema ' + $msg) } }
  foreach ($t in $tabs) {
    $name = $t.name
    $td = $null
    try { $td = $db.TableDefs.Item($name) } catch { $n[1]++; [void]$mm.Add("MISMATCH schema ${name}: no such table: " + $_.Exception.Message); continue }
    if ($t.cols.Count -gt 0) {
      & $ok ([int]$td.Fields.Count -eq $t.cols.Count) "$name Fields.Count $($td.Fields.Count), expected $($t.cols.Count)"
      for ($i = 0; $i -lt $t.cols.Count; $i++) {
        $c = $t.cols[$i]
        $got = 'none'
        $good = $false
        try {
          $f = $td.Fields.Item($i)
          $size = [int]$f.Size
          $attr = [int]$f.Attributes -band 19
          $got = "$($f.Name) type $($f.Type) size $size attr $attr (raw $($f.Attributes))"
          $sizeOk = ($c.dao -in 11, 12) -or ($size -eq $c.size)
          $good = ([string]$f.Name -ceq $c.name) -and ([int]$f.Type -eq $c.dao) -and $sizeOk -and ($attr -eq $c.attr)
        } catch { $got = 'ERROR ' + $_.Exception.Message }
        & $ok $good "$name field $i got $got, expected $($c.name) type $($c.dao) size $($c.size) attr $($c.attr)"
      }
    }
    if ($t.state -eq 'new') { & $ok ([int]$td.Indexes.Count -eq $t.idx.Count) "$name Indexes.Count $($td.Indexes.Count), expected $($t.idx.Count)" }
    foreach ($x in $t.idx) {
      $got = 'none'
      $good = $false
      try {
        $ix = $td.Indexes.Item($x.name)
        $cols = New-Object System.Collections.ArrayList
        for ($i = 0; $i -lt $ix.Fields.Count; $i++) {
          $fx = $ix.Fields.Item($i)
          [void]$cols.Add([string]$fx.Name + $(if (([int]$fx.Attributes -band 1) -ne 0) { ' DESC' } else { '' }))
        }
        $colText = $cols -join ','
        $got = "primary $($ix.Primary) unique $($ix.Unique) ignorenulls $($ix.IgnoreNulls) required $($ix.Required) cols $colText"
        $good = ([bool]$ix.Primary -eq $x.primary) -and ([bool]$ix.Unique -eq $x.unique) -and ([bool]$ix.IgnoreNulls -eq $x.ign) -and ([bool]$ix.Required -eq $x.req) -and ($colText -ceq $x.cols)
      } catch { $got = 'ERROR ' + $_.Exception.Message }
      & $ok $good "$name index $($x.name) got $got, expected primary $($x.primary) unique $($x.unique) ignorenulls $($x.ign) required $($x.req) cols $($x.cols)"
    }
    if ($t.state -eq 'new') {
      $owner = 'ERROR'
      try { $owner = OwnerOf $db $name } catch { $owner = 'ERROR ' + $_.Exception.Message }
      if ($refOwner -eq '?') { [void]$info.Add("INFO owner of $name is '$owner' (no reference owner to compare)") }
      else { & $ok ($owner -ceq $refOwner) "$name owner '$owner', expected '$refOwner'" }
      if ($name -eq 'n_all' -and $created) {
        try {
          $want = [DateTime]::FromOADate([double]::Parse($created, $inv))
          $diff = [Math]::Abs(($td.DateCreated - $want).TotalSeconds)
          [void]$info.Add("INFO CREATED $name DateCreated $($td.DateCreated.ToString('yyyy-MM-dd HH:mm:ss', $inv)) expected $($want.ToString('yyyy-MM-dd HH:mm:ss', $inv)) " + $(if ($diff -lt 2) { 'same' } else { 'DIFFERENT' }))
        } catch { [void]$info.Add("INFO CREATED $name " + $_.Exception.Message) }
      }
    }
  }
  @{ n = $n; mismatches = $mm; info = $info }
}

# 3. ROWS: the `value` lines of $names (rows in $gone skipped) and each table's row count
# (expectation rows + $delta).
function RunRows($db, $E, $names, $gone, $delta) {
  $n = @(0, 0)
  $mm = New-Object System.Collections.ArrayList
  $row = $null; $rowKey = ''
  foreach ($f in $E.vals) {
    $table = $f[1]
    if ($names -notcontains $table) { continue }
    $keycol = $f[2]; $key = $f[3]; $col = $f[4]; $type = $f[5]; $exp = $f[6]
    if ($gone.ContainsKey("$table|$key")) { continue }
    $n[1]++
    try {
      if ($rowKey -ne "$table|$keycol|$key") {
        CloseRs $row; $row = $null
        $row = $db.OpenRecordset("SELECT * FROM [$table] WHERE [$keycol] = $key", 4)
        $rowKey = "$table|$keycol|$key"
      }
      if ($row.EOF) { $got = 'NOROW' } else { $got = RenderField $row.Fields.Item($col) $type }
    } catch { $got = 'ERROR ' + $_.Exception.Message }
    if (Same $exp $got $type) { $n[0]++ } else {
      $shown = if ($got.Length -gt 300) { $got.Substring(0, 300) + '...' } else { $got }
      $head = ($f[0..5] -join ' ')
      [void]$mm.Add("MISMATCH value $head expected=$exp got=$shown")
    }
  }
  CloseRs $row
  foreach ($name in $names) {
    $n[1]++
    try {
      $rs = $db.OpenRecordset("SELECT COUNT(*) FROM [$name]", 4)
      $got = [int]$rs.Fields.Item(0).Value
      CloseRs $rs
      $want = $E.tabs[$name].rows
      if ($delta.ContainsKey($name)) { $want += $delta[$name] }
      if ($got -eq $want) { $n[0]++ } else { [void]$mm.Add("MISMATCH count $name got=$got expected=$want") }
    } catch { [void]$mm.Add("MISMATCH count $name ERROR " + $_.Exception.Message) }
  }
  @{ n = $n; mismatches = $mm }
}

# 4. SEEK: $lines are string[] (kind, table, keycol, key, index, keytype, parts). A `seek` of a key in
# $gone must find nothing; a `seekk` finds a row with the same key parts ($withK false: skipped).
function RunSeeks($db, $lines, $names, $gone, [bool] $withK) {
  $n = @(0, 0)
  $mm = New-Object System.Collections.ArrayList
  $rsCache = @{}
  foreach ($f in $lines) {
    $kind = $f[0]; $table = $f[1]; $keycol = $f[2]; $key = $f[3]; $index = $f[4]; $keytype = $f[5]; $parts = $f[6]
    if ($names -notcontains $table) { continue }
    if ($kind -eq 'seekk' -and -not $withK) { continue }
    $n[1]++
    $got = ''; $exp = ''
    try {
      $sk = "$table|$index"
      if (-not $rsCache.ContainsKey($sk)) {
        $rs = $db.OpenRecordset($table, 1)
        SetIndex $rs $index
        $rsCache[$sk] = $rs
      }
      $rs = $rsCache[$sk]
      $vals = @($parts.Split('|') | ForEach-Object { KeyValue $_ })
      $sargs = @('=') + $vals
      [void][System.__ComObject].InvokeMember('Seek', [Reflection.BindingFlags]::InvokeMethod, $null, $rs, $sargs)
      if ($kind -eq 'seek') {
        $exp = if ($gone.ContainsKey("$table|$key")) { 'NOMATCH' } else { "FOUND $key" }
        if ($rs.NoMatch) { $got = 'NOMATCH' } else { $got = 'FOUND ' + (RenderField $rs.Fields.Item($keycol) $keytype) }
      } else {
        $exp = 'FOUND ' + $parts
        if ($rs.NoMatch) { $got = 'NOMATCH' } else {
          $ix = $db.TableDefs.Item($table).Indexes.Item($index)
          $have = @()
          $ps = $parts.Split('|')
          for ($i = 0; $i -lt $ps.Count; $i++) {
            $ty = $ps[$i].Substring(0, $ps[$i].IndexOf([char]58))
            $have += ($ty + ':' + (RenderField $rs.Fields.Item([string]$ix.Fields.Item($i).Name) $ty))
          }
          $got = 'FOUND ' + ($have -join '|')
        }
      }
    } catch { $got = 'ERROR ' + $_.Exception.Message }
    if ([string]::Equals($exp, $got, [StringComparison]::Ordinal)) { $n[0]++ } else {
      $shown = if ($got.Length -gt 300) { $got.Substring(0, 300) + '...' } else { $got }
      $head = ($f[0..4] -join ' ')
      [void]$mm.Add("MISMATCH $head expected=$exp got=$shown")
    }
  }
  foreach ($r in $rsCache.Values) { CloseRs $r }
  @{ n = $n; mismatches = $mm }
}

# 5. ORDER: $lines are string[] (order, table, idcol, -, index, -, cols).
function RunOrders($db, $lines, $names) {
  $n = @(0, 0)
  $mm = New-Object System.Collections.ArrayList
  foreach ($f in $lines) {
    if ($names -notcontains $f[1]) { continue }
    $n[1]++
    try { $r = OrderCheck $db $f[1] $f[2] $f[4] $f[6] } catch { $r = 'ERROR ' + $_.Exception.Message }
    if ($r -eq 'ok') { $n[0]++ } else {
      $shown = if ($r.Length -gt 300) { $r.Substring(0, 300) + '...' } else { $r }
      [void]$mm.Add("MISMATCH order $($f[1]) $($f[4]) ($($f[6])): $shown")
    }
  }
  @{ n = $n; mismatches = $mm }
}

# 6. MUTATE, in the order of the header. Fills $gone ("n_all|id") and $added (seek lines of the rows it
# added); $delta gets n_all: inserted - deleted. Returns @{ error; lines }.
function Mutate($db, $E, $gone, $added, $delta) {
  $r = @{ error = 'none'; lines = (New-Object System.Collections.ArrayList) }
  $rs = $null
  try {
    $hasT255 = $false
    foreach ($x in $E.tabs['n_all'].idx) { if ($x.name -eq 'ux_t255') { $hasT255 = $true } }
    $ins = 0
    $rs = $db.OpenRecordset('n_all', 1)
    for ($k = 1; $k -le $MUT_INSERTS; $k++) {
      $rs.AddNew()
      SetF $rs 'c_bool' ($k % 2 -eq 0)
      SetF $rs 'c_byte' ([byte]($k % 256))
      SetF $rs 'c_int' ([int16]($rnd.Next(-30000, 30000)))
      SetF $rs 'c_long' ([int]($rnd.Next(-1000, 1000)))
      SetF $rs 'c_double' ([double]($rnd.Next(-100000, 100000)) / 8)
      SetF $rs 'c_date' (([DateTime]'2026-01-01').AddMinutes($k))
      SetF $rs 'c_t50' ([string]('vmrow' + $k.ToString('0000')))
      SetF $rs 'c_t255' ([string]('vm255-' + $k.ToString('0000')))
      $memo = if ($k % 10 -eq 0) { 'm' * (5000 + $k) } else { "vm memo $k" }
      SetF $rs 'c_memo' ([string]$memo)
      try { $rs.Update() } catch {
        $r.error = "insert $k " + $_.Exception.Message
        try { $rs.CancelUpdate() } catch {}
        break
      }
      $ins++
    }
    CloseRs $rs; $rs = $null
    [void]$r.lines.Add("MUTATE inserted=$ins of $MUT_INSERTS")
    if ($ins -ne $MUT_INSERTS) { $r.error = "inserted $ins of ${MUT_INSERTS}: " + $r.error; return $r }
    Log 'mutate: inserted'

    # The rows we added, to be sought later.
    $rs = $db.OpenRecordset("SELECT id, c_t50, c_t255 FROM n_all WHERE c_t50 LIKE 'vmrow*'", 4)
    while (-not $rs.EOF) {
      $id = [string]$rs.Fields.Item('id').Value
      [void]$added.Add(@('seek', 'n_all', 'id', $id, 'PrimaryKey', 'Long', "Long:$id"))
      # Values into variables first: in command mode `Esc ([string]$x.Value)` passes `.Value` as a
      # second argument and Esc sees an empty string.
      $t50 = [string]$rs.Fields.Item('c_t50').Value
      $t255 = [string]$rs.Fields.Item('c_t255').Value
      if ($t50.Length -eq 0) { throw "added row $id read back with an empty c_t50" }
      [void]$added.Add(@('seek', 'n_all', 'id', $id, 'ux_t50', 'Long', ('Text:' + (Esc $t50))))
      if ($hasT255) { [void]$added.Add(@('seek', 'n_all', 'id', $id, 'ux_t255', 'Long', ('Text:' + (Esc $t255)))) }
      $rs.MoveNext()
    }
    CloseRs $rs; $rs = $null
    if (($added.Count / $(if ($hasT255) { 3 } else { 2 })) -ne $MUT_INSERTS) { $r.error = "found $($added.Count) seek lines for the added rows"; return $r }

    $rs = $db.OpenRecordset('SELECT id FROM n_all', 4)
    $all = New-Object System.Collections.ArrayList
    while (-not $rs.EOF) { [void]$all.Add([string]$rs.Fields.Item(0).Value); $rs.MoveNext() }
    CloseRs $rs; $rs = $null
    $pick = @($all | Sort-Object { $rnd.Next() } | Select-Object -First $MUT_DELETES)
    $db.Execute('DELETE FROM n_all WHERE id IN (' + ($pick -join ',') + ')', 128)
    $del = [int]$db.RecordsAffected
    foreach ($k in $pick) { $gone["n_all|$k"] = $true }
    $delta['n_all'] = $ins - $del
    [void]$r.lines.Add("MUTATE deleted=$del of $MUT_DELETES (n_all had $($all.Count) rows)")
    if ($del -ne $MUT_DELETES) { $r.error = "deleted $del of $MUT_DELETES"; return $r }
    Log 'mutate: deleted'

    $db.Execute('CREATE INDEX ix_vm ON n_all (c_long)', 128)
    $db.Execute('ALTER TABLE n_all ADD COLUMN c_vm LONG', 128)
    $db.Execute('CREATE TABLE z_vm (id COUNTER PRIMARY KEY, s TEXT(20))', 128)
    foreach ($v in 'r1', 'r2', 'r3') { $db.Execute("INSERT INTO z_vm (s) VALUES ('$v')", 128) }
    $db.Execute('DROP TABLE n_empty', 128)
    [void]$r.lines.Add('MUTATE ddl ok (ix_vm, c_vm, z_vm + 3 rows, n_empty dropped)')
    Log 'mutate: ddl'
  } catch { $r.error = $_.Exception.Message }
  CloseRs $rs
  $r
}

# z_vm made by the MUTATE phase, as DAO reports it.
function CheckZvm($db) {
  $n = @(0, 0)
  $mm = New-Object System.Collections.ArrayList
  $n[1]++
  try {
    $td = $db.TableDefs.Item('z_vm')
    $f0 = $td.Fields.Item(0); $f1 = $td.Fields.Item(1)
    $pk = $false
    for ($i = 0; $i -lt $td.Indexes.Count; $i++) { if ($td.Indexes.Item($i).Primary -and $td.Indexes.Item($i).Fields.Item(0).Name -eq 'id') { $pk = $true } }
    $good = ($td.Fields.Count -eq 2) -and ($f0.Name -ceq 'id') -and ([int]$f0.Type -eq 4) -and (([int]$f0.Attributes -band 16) -ne 0) -and ($f1.Name -ceq 's') -and ([int]$f1.Type -eq 10) -and ([int]$f1.Size -eq 20) -and $pk
    if ($good) { $n[0]++ } else { [void]$mm.Add("MISMATCH z_vm schema: id type $($f0.Type) attr $($f0.Attributes), s type $($f1.Type) size $($f1.Size), primary key on id: $pk") }
  } catch { [void]$mm.Add('MISMATCH z_vm schema: ' + $_.Exception.Message) }
  $n[1]++
  try {
    $rs = $db.OpenRecordset('SELECT id, s FROM z_vm ORDER BY id', 4)
    $got = New-Object System.Collections.ArrayList
    while (-not $rs.EOF) { [void]$got.Add([string]$rs.Fields.Item(0).Value + '=' + [string]$rs.Fields.Item(1).Value); $rs.MoveNext() }
    CloseRs $rs
    if (($got -join ',') -ceq '1=r1,2=r2,3=r3') { $n[0]++ } else { [void]$mm.Add('MISMATCH z_vm rows: ' + ($got -join ',')) }
  } catch { [void]$mm.Add('MISMATCH z_vm rows: ' + $_.Exception.Message) }
  @{ n = $n; mismatches = $mm }
}

# 8. ACCESS_OPEN: one child process per file; a repair prompt or a hang reads as TIMEOUT.
$childScript = Join-Path $work 'open.ps1'
Set-Content $childScript -Encoding UTF8 @'
param([string] $Path, [string] $Out, [string] $Table)
$ErrorActionPreference = 'Stop'
$app = New-Object -ComObject Access.Application
try {
  $app.AutomationSecurity = 3   # msoAutomationSecurityForceDisable: no VBA or macro runs
  $app.OpenCurrentDatabase($Path)
  $app.DoCmd.OpenTable($Table)
  $app.DoCmd.Close(0, $Table)  # acTable
  $rows = $app.CurrentDb().OpenRecordset("SELECT COUNT(*) FROM [$Table]").Fields.Item(0).Value
  $app.CloseCurrentDatabase()
  Set-Content $Out "OK forcedisable=3 table_rows=$rows"
} catch { Set-Content $Out ("ERROR " + $_.Exception.Message) } finally {
  $app.Quit(); [void][Runtime.InteropServices.Marshal]::ReleaseComObject($app)
}
'@
$psExe = "$env:WINDIR\SysWOW64\WindowsPowerShell\v1.0\powershell.exe"
function AccessOpen([string] $src, [string] $table, [int] $wantRows) {
  $name = Split-Path $src -Leaf
  $d = Join-Path $work ('open_' + $name)
  Copy-Item $src $d -Force
  Set-ItemProperty $d -Name IsReadOnly -Value $false
  $out = Join-Path $work "$name.open.txt"
  Remove-Item $out -ErrorAction SilentlyContinue
  $argv = @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $childScript, $d, $out, $table)
  $sw = [Diagnostics.Stopwatch]::StartNew()
  $p = Start-Process $psExe -ArgumentList $argv -PassThru -WindowStyle Hidden
  $done = $p.WaitForExit($OpenTimeoutSec * 1000)
  if (-not $done) {
    $p | Stop-Process -Force
    Get-Process MSACCESS -ErrorAction SilentlyContinue | Stop-Process -Force
  }
  $r = if (Test-Path $out) { (Get-Content $out -Raw).Trim() } else { 'NO-OUTPUT' }
  if (-not $done) { $r = "TIMEOUT after $OpenTimeoutSec s, child said: $r" }
  $good = $done -and ($r -match "^OK forcedisable=3 table_rows=$wantRows\b")
  @{ ok = $good; line = "ACCESS_OPEN $r ($([int]$sw.Elapsed.TotalSeconds) s)" }
}

# One counted phase: the label with ok/total, its INFO lines, then its mismatches.
function ReportN([string] $label, $res, [ref] $ok) {
  "$label $($res.n[0])/$($res.n[1])"
  if ($res.n[0] -ne $res.n[1]) { $ok.Value = $false }
  if ($res.info) { $res.info }
  $res.mismatches
}

# The same, run under a catch: an exception is a failed phase.
function Phase([string] $label, [scriptblock] $body, [ref] $ok) {
  try { $res = & $body; ReportN $label $res $ok } catch { "$label ERROR " + $_.Exception.Message; $ok.Value = $false }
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
  $exp = $src.FullName + '.expect.tsv'
  if (-not (Test-Path -LiteralPath $exp)) { "SKIP $name (no .expect.tsv)"; continue }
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

    $E = ParseExpect $exp
    $newTabs = @($E.tabs.Values | Where-Object { $_.state -eq 'new' })
    $newNames = @($newTabs | ForEach-Object { $_.name })
    $allNames = @($E.tabs.Keys)
    $dataNames = $allNames
    "LINES pre_tables=$($E.pre.Count) pre_queries=$($E.preq.Count) tables=$($allNames -join ',') values=$($E.vals.Count) seeks=$($E.seeklines.Count) orders=$($E.orderlines.Count)"

    $local = Join-Path $work $name
    Copy-Item $src.FullName $local -Force
    Set-ItemProperty $local -Name IsReadOnly -Value $false
    $db = $dbe.OpenDatabase($local, $true, $false)                        # exclusive, read-write

    $refName = $E.meta['owner_ref']
    $refDoc = if ($refName -ne '-') { $refName } else { 'MSysObjects' }
    $refOwner = '?'
    try { $refOwner = OwnerOf $db $refDoc; "OWNER_REF $(if ($refName -ne '-') { 'user table ' + $refName } else { 'msysobjects (the base has no user table)' }) owner='$refOwner'" }
    catch { "OWNER_REF ERROR $refDoc has no Document: " + $_.Exception.Message + ' (owners are not compared)' }
    $gone = @{}; $delta = @{}

    # The census tables DAO does not find on the unmodified base (differential for BASELINE).
    $hiddenOnBase = @{}
    $baseSrc = $src.FullName + '.base'
    if (Test-Path -LiteralPath $baseSrc) {
      $baseCopy = Join-Path $work ($name + '.base' + $src.Extension)
      Copy-Item $baseSrc $baseCopy -Force
      Set-ItemProperty $baseCopy -Name IsReadOnly -Value $false
      $bdb = $dbe.OpenDatabase($baseCopy, $false, $true)                  # shared, read-only
      foreach ($t in $E.pre) {
        try { [void]$bdb.TableDefs.Item($t.name) } catch { $hiddenOnBase[$t.name.ToLower()] = $true }
      }
      $bdb.Close(); Release $bdb
      "BASE_HIDDEN $($hiddenOnBase.Count)" + $(if ($hiddenOnBase.Count) { ' ' + (@($hiddenOnBase.Keys | Sort-Object) -join ',') } else { '' })
    } else { 'BASE_HIDDEN none (no .base file: every census table must resolve)' }

    Log "$name baseline"
    Phase 'BASELINE' { RunBaseline $db $E $newNames $false $hiddenOnBase } ([ref]$ok)
    Log "$name schema"
    Phase 'SCHEMA' { RunSchema $db @($E.tabs.Values) $refOwner ($E.meta['created']) } ([ref]$ok)
    Log "$name rows"
    Phase 'ROWS' { RunRows $db $E $dataNames $gone $delta } ([ref]$ok)
    Log "$name seek"
    Phase 'SEEK' { RunSeeks $db ($E.seeklines) $allNames $gone $true } ([ref]$ok)
    Log "$name order"
    Phase 'ORDER' { RunOrders $db ($E.orderlines) $allNames } ([ref]$ok)

    Log "$name mutate"
    $added = New-Object System.Collections.ArrayList
    $m = Mutate $db $E $gone $added $delta
    $m.lines
    if ($m.error -ne 'none') { "MUTATE FAIL error=$($m.error)"; $ok = $false }
    else {
      # DDL through Execute leaves the cached TableDefs without ix_vm and c_vm.
      $db.TableDefs.Refresh()
      $db.TableDefs.Item('n_all').Indexes.Refresh()
      $db.TableDefs.Item('n_all').Fields.Refresh()
      $mutSeeks = New-Object System.Collections.ArrayList
      foreach ($f in $E.seeklines) { if ($f[1] -eq 'n_all' -and $f[0] -eq 'seek') { [void]$mutSeeks.Add($f) } }
      foreach ($f in $added) { [void]$mutSeeks.Add($f) }
      $mutOrders = New-Object System.Collections.ArrayList
      foreach ($f in $E.orderlines) { if ($f[1] -eq 'n_all') { [void]$mutOrders.Add($f) } }
      [void]$mutOrders.Add(@('order', 'n_all', 'id', '-', 'ix_vm', '-', 'c_long'))
      Log "$name seek after mutate"
      Phase 'SEEK_MUT' { RunSeeks $db $mutSeeks @('n_all') $gone $false } ([ref]$ok)
      Log "$name order after mutate"
      Phase 'ORDER_MUT' { RunOrders $db $mutOrders @('n_all') } ([ref]$ok)
    }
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
      if ($m.error -eq 'none') {
        # What the mutation did to the expectation: c_vm and ix_vm on n_all, n_empty gone, z_vm new.
        $cNames = @($newNames | Where-Object { $_ -ne 'n_empty' }) + @('z_vm')
        $cTabs = New-Object System.Collections.ArrayList
        foreach ($t in $E.tabs.Values) {
          if ($t.name -eq 'n_empty') { continue }
          if ($t.name -eq 'n_all') {
            $c2 = @{ name = $t.name; state = $t.state; rows = $t.rows; cols = (New-Object System.Collections.ArrayList); idx = (New-Object System.Collections.ArrayList) }
            $c2.cols.AddRange($t.cols); $c2.idx.AddRange($t.idx)
            [void]$c2.cols.Add(@{ name = 'c_vm'; type = 'Long'; dao = 4; size = 4; attr = 1 })
            [void]$c2.idx.Add(@{ name = 'ix_vm'; primary = $false; unique = $false; ign = $false; req = $false; cols = 'c_long' })
            [void]$cTabs.Add($c2)
          } else { [void]$cTabs.Add($t) }
        }
        $cData = @($dataNames | Where-Object { $_ -ne 'n_empty' })
        $cOrders = New-Object System.Collections.ArrayList
        foreach ($f in $E.orderlines) { if ($f[1] -ne 'n_empty') { [void]$cOrders.Add($f) } }
        [void]$cOrders.Add(@('order', 'n_all', 'id', '-', 'ix_vm', '-', 'c_long'))
        $cSeeks = New-Object System.Collections.ArrayList
        foreach ($f in $E.seeklines) { if ($f[1] -ne 'n_empty') { [void]$cSeeks.Add($f) } }
        foreach ($f in $added) { [void]$cSeeks.Add($f) }
        $cAll = @($allNames | Where-Object { $_ -ne 'n_empty' })
        Log "$name baseline after compact"
        Phase 'BASELINE_COMPACT' { RunBaseline $db $E $cNames $true $hiddenOnBase } ([ref]$ok)
        Log "$name schema after compact"
        Phase 'SCHEMA_COMPACT' {
          $res = RunSchema $db @($cTabs) $refOwner ''
          $res.n[1]++
          try { [void]$db.TableDefs.Item('n_empty'); [void]$res.mismatches.Add('MISMATCH schema n_empty still exists') } catch { $res.n[0]++ }
          $z = CheckZvm $db
          $res.n[0] += $z.n[0]; $res.n[1] += $z.n[1]
          foreach ($x in $z.mismatches) { [void]$res.mismatches.Add($x) }
          $res
        } ([ref]$ok)
        Log "$name rows after compact"
        Phase 'ROWS_COMPACT' { RunRows $db $E $cData $gone $delta } ([ref]$ok)
        Log "$name seek after compact"
        Phase 'SEEK_COMPACT' { RunSeeks $db $cSeeks $cAll $gone $false } ([ref]$ok)
        Log "$name order after compact"
        Phase 'ORDER_COMPACT' { RunOrders $db $cOrders $cAll } ([ref]$ok)
      } else { 'COMPACT checks skipped: the MUTATE phase failed'; $ok = $false }
      $db.Close(); Release $db; $db = $null
      $cdir = Join-Path $Dir 'compacted'
      New-Item -ItemType Directory $cdir -Force | Out-Null
      Copy-Item $compact (Join-Path $cdir $name) -Force
      'SHA256_COMPACTED ' + (Get-FileHash $compact -Algorithm SHA256).Hash.ToLower()
    } catch { 'COMPACT FAIL ' + $_.Exception.Message; $ok = $false }

    Log "$name access open"
    $o = AccessOpen $src.FullName 'n_all' ($E.tabs['n_all'].rows)
    $o.line
    if (-not $o.ok) { $ok = $false }
  } catch {
    'ERROR ' + $_.Exception.Message
    $ok = $false
  } finally {
    if ($db) { try { $db.Close() } catch {}; Release $db }
  }
  if ($ok) { 'RESULT PASS' } else { 'RESULT FAIL'; $failed++ }
  Log "$name done $(if ($ok) { 'PASS' } else { 'FAIL' })"
}
if ($ran -eq 0) { 'ERROR no .mdb/.accdb with a .expect.tsv in ' + $Dir; $failed++ }
Release $dbe
Log 'end'
Stop-Transcript | Out-Null
exit ([int]($failed -gt 0))
