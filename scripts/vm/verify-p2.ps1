# Oracle check for P2 write support (docs/write-plan-p2.md, bead B9): for every
# .mdb/.accdb in -Dir that has a <file>.values.tsv (written by the ignored test
# emit_p2_vm_outputs into target/vm-p2/), opens a copy through DAO and
#   1. checks every value / count / absent / seek line of the .tsv,
#   2. does the touch lines: Access edits a row jetdb wrote or moved, re-reads
#      it and deletes it,
#   3. inserts into and deletes from a fresh p1_probe table,
#   4. compacts and checks the lines again (touched rows are gone by then),
#   5. copies the mutated pre-compact file to <Dir>\mutated\ for fsck on the Mac.
# Run from the Mac:
#   scripts/vm/vmrun.sh scripts/vm/verify-p2.ps1 -Dir 'Z:\...\vm-p2'
# Output per file: FILE, SHA256_IN, SHA256_MATCH, CHECK n/m, MISMATCH lines,
# TOUCH, MUTATE, COMPACT, CHECK_COMPACT n/m, SHA256_MUTATED, RESULT PASS|FAIL.
# Exit code 1 if any file FAILs. The .tsv format is documented by the test.
# This file is ASCII: PowerShell 5.1 reads a BOM-less script in the ANSI code page.
param([Parameter(Mandatory)] [string] $Dir)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = 'C:\jetdb-vm\p2verify'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work -Force | Out-Null
$rnd = New-Object System.Random
$inv = [Globalization.CultureInfo]::InvariantCulture
$sha = [System.Security.Cryptography.SHA256]::Create()
$dbe = New-Object -ComObject DAO.DBEngine.120
$TAB = [char]9

function Release($o) { if ($o) { try { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($o) } catch {} } }
function CloseRs($rs) { if ($rs) { try { $rs.Close() } catch {}; Release $rs } }

# Late-bound set: `$fld.Value = $v` mis-casts inside functions, and @($v) would unroll a byte[].
function SetF($rs, [string] $name, $v) {
  $a = New-Object object[] 1
  $a[0] = $v
  [void][System.__ComObject].InvokeMember('Value', [Reflection.BindingFlags]::SetProperty, $null, $rs.Fields.Item($name), $a)
}

function Esc([string] $s) {
  $s.Replace('\', '\\').Replace("`t", '\t').Replace("`n", '\n').Replace("`r", '\r')
}

function Unesc([string] $s) {
  [regex]::Replace($s, '\\(.)', [System.Text.RegularExpressions.MatchEvaluator]{
    param($m)
    switch ($m.Groups[1].Value) { 't' { "`t" } 'n' { "`n" } 'r' { "`r" } default { $m.Groups[1].Value } }
  })
}

function Sha256Hex([byte[]] $b) {
  'sha256:' + [BitConverter]::ToString($sha.ComputeHash($b)).Replace('-', '').ToLower()
}

# The bytes of a Binary or OLE field, in chunks (a 2.5 MB value in one GetChunk is not safe).
function FieldBytes($fld, [string] $type) {
  if ($type -eq 'Binary') { return , ([byte[]]$fld.Value) }
  $size = [int]$fld.FieldSize
  $ms = New-Object System.IO.MemoryStream
  $off = 0
  while ($off -lt $size) {
    $chunk = $fld.GetChunk($off, [Math]::Min(32768, $size - $off))
    if ($null -eq $chunk) { break }
    $b = [byte[]]$chunk
    if ($b.Length -eq 0) { break }
    $ms.Write($b, 0, $b.Length)
    $off += $b.Length
  }
  , $ms.ToArray()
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
    { $_ -in 'Binary', 'Ole' } { return (Sha256Hex (FieldBytes $fld $type)) }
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

# WHERE clause (without the keyword) for the row of $table whose $keycol is $key.
function KeyCrit($db, [string] $table, [string] $keycol, [string] $key) {
  $t = [int]$db.TableDefs.Item($table).Fields.Item($keycol).Type
  if ($t -eq 10) { return "[$keycol] = '" + $key.Replace("'", "''") + "'" }
  return "[$keycol] = $key"
}

function OpenRows($db, [string] $table, [string] $keycol, [string] $key, [int] $kind) {
  $db.OpenRecordset("SELECT * FROM [$table] WHERE " + (KeyCrit $db $table $keycol $key), $kind)   # 2 dynaset, 4 snapshot
}

function SeekKey($db, [string] $table, [string] $index, [string] $keycol, [string] $key) {
  $rs = $db.OpenRecordset($table, 1)                                      # dbOpenTable
  try {
    $t = [int]$rs.Fields.Item($keycol).Type
    $kv = if ($t -eq 10) { $key } else { [int]$key }
    [void][System.__ComObject].InvokeMember('Index', [Reflection.BindingFlags]::SetProperty, $null, $rs, @($index))
    [void][System.__ComObject].InvokeMember('Seek', [Reflection.BindingFlags]::InvokeMethod, $null, $rs, @('=', $kv))
    if ($rs.NoMatch) { return '0' } else { return '1' }
  } finally { CloseRs $rs }
}

# Runs the non-touch lines against $db. $gone: "table|key" of rows Access deleted (their value and
# seek lines become absent); $adj: table -> rows to subtract from its count line.
# Returns @{ ok; total; mismatches } (the caller prints the mismatches: output here would mix with the result).
function RunChecks($db, $lines, $gone, $adj) {
  $ok = 0; $total = 0
  $mm = New-Object System.Collections.ArrayList
  foreach ($l in $lines) {
    $f = $l.Split($TAB)
    $kind = $f[0]; $table = $f[1]; $keycol = $f[2]; $key = $f[3]; $col = $f[4]; $type = $f[5]; $exp = $f[6]
    if ($gone.ContainsKey("$table|$key") -and ($kind -eq 'value' -or $kind -eq 'seek')) { $kind = 'absent'; $exp = '-' }
    if ($kind -eq 'count' -and $adj.ContainsKey($table)) { $exp = [string]([int]$exp - $adj[$table]) }
    $total++
    $got = ''
    $rs = $null
    try {
      switch ($kind) {
        'value' {
          $rs = OpenRows $db $table $keycol $key 4
          if ($rs.EOF) { $got = 'NOROW' }
          else {
            $got = RenderField $rs.Fields.Item($col) $type
            $rs.MoveNext()
            if (-not $rs.EOF) { $got = 'DUPLICATE ' + $got }
          }
        }
        'count' {
          $rs = $db.OpenRecordset("SELECT COUNT(*) FROM [$table]", 4)
          $got = [string]$rs.Fields.Item(0).Value
        }
        'absent' {
          $rs = OpenRows $db $table $keycol $key 4
          if ($rs.EOF) { $got = '-' } else { $got = 'PRESENT' }
          $exp = '-'
        }
        'seek' { $got = SeekKey $db $table $col $keycol $key }
        default { $got = 'UNKNOWN KIND' }
      }
    } catch { $got = 'ERROR ' + $_.Exception.Message }
    CloseRs $rs
    $good = $false
    try { $good = Same $exp $got } catch { $good = $false }
    if ($good) { $ok++ } else {
      $shown = if ($got.Length -gt 200) { $got.Substring(0, 200) + '...' } else { $got }
      [void]$mm.Add('MISMATCH ' + $l.Substring(0, [Math]::Min(300, $l.Length)) + ' got=' + $shown)
    }
  }
  @{ ok = $ok; total = $total; mismatches = $mm }
}

# Access edits one column of a row jetdb wrote, re-reads it and deletes the row.
function Touch($db, [string] $line, $gone, $adj) {
  $f = $line.Split($TAB)
  $table = $f[1]; $keycol = $f[2]; $key = $f[3]; $col = $f[4]; $type = $f[5]; $exp = $f[6]
  $rs = $null
  try {
    $rs = OpenRows $db $table $keycol $key 2
    if ($rs.EOF) { throw 'row not found' }
    $v = switch ($type) {
      { $_ -in 'Currency', 'Decimal' } { [decimal]::Parse($exp, $inv) }
      'Long' { [int]$exp }
      'Int' { [int16]$exp }
      'Byte' { [byte]$exp }
      { $_ -in 'Text', 'Memo' } { Unesc $exp }
      default { throw "touch of a $type column is not supported" }
    }
    $rs.Edit()
    SetF $rs $col $v
    $rs.Update()
    CloseRs $rs; $rs = $null
    $rs = OpenRows $db $table $keycol $key 4
    $got = RenderField $rs.Fields.Item($col) $type
    if (-not (Same $exp $got)) { throw "re-read $col got=$got" }
    CloseRs $rs; $rs = $null
    $rs = OpenRows $db $table $keycol $key 2
    $rs.Delete()
    CloseRs $rs; $rs = $null
    $rs = OpenRows $db $table $keycol $key 4
    if (-not $rs.EOF) { throw 'row still there after Delete' }
    $gone["$table|$key"] = $true
    if ($adj.ContainsKey($table)) { $adj[$table]++ } else { $adj[$table] = 1 }
    'TOUCH ok ' + $table + ' ' + $key
    return
  } catch {
    'TOUCH FAIL ' + $table + ' ' + $key + ' ' + $_.Exception.Message
  } finally { CloseRs $rs }
}

# The P1 mutation of verify.ps1: random rows into a table, then every other one deleted.
function RandStr([int] $n) {
  $c = 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 '
  $sb = New-Object System.Text.StringBuilder
  foreach ($i in 1..$n) { [void]$sb.Append($c[$rnd.Next($c.Length)]) }
  $sb.ToString()
}

function FieldValue($f, [int] $i, [bool] $full, [int] $base) {
  switch ($f.Type) {
    1 { return ($i % 2 -eq 0) }
    2 { return [byte](($base + $i) % 250) }
    3 { return [int16]($base + $i) }
    4 { return [int](1000000 + $base * 100 + $i) }
    { $_ -in 5, 6, 7, 20 } { return [double]($i + 0.5) }
    8 { return [DateTime]::Now }
    10 { $n = [int]$f.Size; if (-not $full) { $n = [Math]::Max(1, $rnd.Next([int]($n / 2), $n + 1)) }; return (RandStr $n) }
    12 { return (RandStr 100) }
    default { return $null }
  }
}

function Mutate($db, [string] $name, [int] $n, [bool] $full) {
  $r = @{ inserted = 0; deleted = 0; error = 'none' }
  $rs = $null
  try {
    $rs = $db.OpenRecordset($name, 1)                                     # dbOpenTable
    $fields = @(foreach ($f in $rs.Fields) { if (-not ($f.Attributes -band 16)) { $f } })   # skip AutoNumber
    $base = $rnd.Next(1000, 20000)
    $bms = New-Object System.Collections.ArrayList
    foreach ($i in 1..$n) {
      $rs.AddNew()
      foreach ($f in $fields) {
        $v = FieldValue $f $i $full $base
        if ($null -eq $v) { continue }
        try { SetF $rs $f.Name $v } catch {}
      }
      try { $rs.Update() } catch { $r.error = $_.Exception.Message; try { $rs.CancelUpdate() } catch {}; break }
      $rs.Bookmark = $rs.LastModified
      [void]$bms.Add($rs.Bookmark)
      $r.inserted++
    }
    for ($k = 0; $k -lt $bms.Count; $k += 2) {
      $rs.Bookmark = $bms[$k]; $rs.Delete(); $r.deleted++
    }
  } catch { $r.error = $_.Exception.Message }
  CloseRs $rs
  $r
}

$failed = 0
$sums = @{}
$sumFile = Join-Path $Dir 'sha256.txt'
if (Test-Path -LiteralPath $sumFile) {
  foreach ($l in Get-Content -LiteralPath $sumFile) {
    if ($l -match '^([0-9a-fA-F]{64})\s+(.+)$') { $sums[$Matches[2].Trim()] = $Matches[1].ToLower() }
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
  $db = $null
  try {
    $hash = (Get-FileHash $src.FullName -Algorithm SHA256).Hash.ToLower()
    "SHA256_IN $hash"
    if ($sums.ContainsKey($name) -and $sums[$name] -eq $hash) { 'SHA256_MATCH ok' } else { 'SHA256_MATCH FAIL (sha256.txt has ' + $sums[$name] + ')'; $ok = $false }

    $lines = @([IO.File]::ReadAllLines($tsv, [Text.Encoding]::UTF8) | Select-Object -Skip 1 | Where-Object { $_ })
    $checks = @($lines | Where-Object { -not $_.StartsWith('touch' + $TAB) })
    $touches = @($lines | Where-Object { $_.StartsWith('touch' + $TAB) })

    $local = Join-Path $work $name
    Copy-Item $src.FullName $local -Force
    Set-ItemProperty $local -Name IsReadOnly -Value $false
    $db = $dbe.OpenDatabase($local, $true, $false)                        # exclusive, read-write

    $gone = @{}; $adj = @{}
    $c = RunChecks $db $checks $gone $adj
    "CHECK $($c.ok)/$($c.total)"
    $c.mismatches
    if ($c.ok -ne $c.total) { $ok = $false }

    foreach ($t in $touches) {
      $r = @(Touch $db $t $gone $adj)
      $r
      if (-not ($r | Where-Object { $_ -like 'TOUCH ok*' })) { $ok = $false }
    }
    if (-not $touches) { 'TOUCH none' }

    try { $db.Execute('DROP TABLE p1_probe', 128) } catch {}
    $m = @{ inserted = 0; deleted = 0; error = 'none' }
    try {
      $db.Execute('CREATE TABLE p1_probe (id COUNTER PRIMARY KEY, t TEXT(255))', 128)
      $m = Mutate $db 'p1_probe' 200 $true
    } catch { $m.error = $_.Exception.Message }
    "MUTATE p1_probe inserted=$($m.inserted) deleted=$($m.deleted) error=$($m.error)"
    if ($m.error -ne 'none') { $ok = $false }
    $db.Close(); Release $db; $db = $null

    $mdir = Join-Path $Dir 'mutated'
    New-Item -ItemType Directory $mdir -Force | Out-Null
    Copy-Item $local (Join-Path $mdir $name) -Force
    'SHA256_MUTATED ' + (Get-FileHash $local -Algorithm SHA256).Hash.ToLower()

    $compact = Join-Path $work ('c_' + $name)
    $post = $null
    try {
      $dbe.CompactDatabase($local, $compact)
      $db = $dbe.OpenDatabase($compact, $false, $true)
      'COMPACT ok'
      $after = @($checks) + @("count${TAB}p1_probe${TAB}-${TAB}-${TAB}-${TAB}-${TAB}$($m.inserted - $m.deleted)")
      $c = RunChecks $db $after $gone $adj
      "CHECK_COMPACT $($c.ok)/$($c.total)"
      $c.mismatches
      if ($c.ok -ne $c.total) { $ok = $false }
      $db.Close(); Release $db; $db = $null
    } catch { 'COMPACT FAIL ' + $_.Exception.Message; $ok = $false }
  } catch {
    'ERROR ' + $_.Exception.Message
    $ok = $false
  } finally {
    if ($db) { try { $db.Close() } catch {}; Release $db }
  }
  if ($ok) { 'RESULT PASS' } else { 'RESULT FAIL'; $failed++ }
}
if ($ran -eq 0) { 'ERROR no .mdb/.accdb with a .values.tsv in ' + $Dir; $failed++ }
Release $dbe
exit ([int]($failed -gt 0))
