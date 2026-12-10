# Oracle check for write support (docs/write-plan-p1.md, lane B5): for every
# .mdb/.accdb in -Dir, mutates a copy through DAO (insert + delete rows into one
# table and into a fresh p1_probe table), compacts the result, and checks that
# row counts survive. Pure DAO (no Access.Application). Run from the Mac:
#   scripts/vm/vmrun.sh scripts/vm/verify.ps1 -Dir 'Z:\...\dir' [-Table name]
# Target table: -Table, else <file>.table.txt next to the file (one line), else
# the user-table step is skipped. The mutated copy lands in <Dir>\mutated\.
# Output is one machine-readable block per file (FILE, SHA256_IN,
# SHA256_MUTATED, TABLE, MUTATE, COMPACT, RESULT); exit code 1 if any FAIL.
param([Parameter(Mandatory)] [string] $Dir, [string] $Table = '')
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$work = 'C:\jetdb-vm\p1'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $work -Force | Out-Null
$rnd = New-Object System.Random
$dbe = New-Object -ComObject DAO.DBEngine.120

function RandStr([int] $n) {
  $c = 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 '
  $sb = New-Object System.Text.StringBuilder
  foreach ($i in 1..$n) { [void]$sb.Append($c[$rnd.Next($c.Length)]) }
  $sb.ToString()
}

# Value for DAO field $f at insert number $i, or $null when the type is left empty.
function FieldValue($f, [int] $i, [bool] $full, [int] $base) {
  switch ($f.Type) {
    1 { return ($i % 2 -eq 0) }                                           # Boolean
    2 { return [byte](($base + $i) % 250) }                               # Byte
    3 { return [int16]($base + $i) }                                      # Integer
    4 { return [int](1000000 + $base * 100 + $i) }                        # Long
    { $_ -in 5, 6, 7, 20 } { return [double]($i + 0.5) }                  # Currency/Single/Double/Decimal
    8 { return [DateTime]::Now }                                          # Date/Time
    10 { $n = [int]$f.Size; if (-not $full) { $n = [Math]::Max(1, $rnd.Next([int]($n / 2), $n + 1)) }; return (RandStr $n) }
    12 { return (RandStr 100) }                                           # Memo
    default { return $null }                                              # binary, GUID, BigInt, attachments...
  }
}

# Inserts $n rows into $name, then deletes every other inserted row.
# Returns @{inserted; deleted; error}. Never throws.
function Mutate($db, [string] $name, [int] $n, [bool] $full) {
  $r = @{ inserted = 0; deleted = 0; error = 'none'; skipped = @{} }
  $rs = $null
  $skip = @{}
  $r.skipped = $skip
  try {
    $rs = $db.OpenRecordset($name, 1)                                     # dbOpenTable
    $fields = @(foreach ($f in $rs.Fields) { if (-not ($f.Attributes -band 16)) { $f } })   # skip AutoNumber
    $est = 0
    foreach ($f in $fields) { if ($f.Type -eq 10) { $est += [int]$f.Size * 3 / 4 } elseif ($f.Type -eq 12) { $est += 100 } else { $est += 8 } }
    if ($n -le 0) { $n = [Math]::Min(2000, [Math]::Max(50, [int][Math]::Ceiling(8192 / [Math]::Max(1, $est)))) }
    $base = $rnd.Next(1000, 20000)
    $bms = New-Object System.Collections.ArrayList
    foreach ($i in 1..$n) {
      $rs.AddNew()
      foreach ($f in $fields) {
        if ($skip.ContainsKey($f.Name)) { continue }
        $v = FieldValue $f $i $full $base
        if ($null -eq $v) { continue }
        # plain `$fld.Value = $v` throws InvalidCastException for Text/Date from inside a function here; late-bound set works
        try { [void][System.__ComObject].InvokeMember('Value', [Reflection.BindingFlags]::SetProperty, $null, $rs.Fields.Item($f.Name), @($v)) }
        catch { $skip[$f.Name] = $_.Exception.Message }   # unfillable (calculated...): leave null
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
  if ($rs) { try { $rs.Close() } catch {} }
  $r
}

# name -> accurate row count for every non-system, non-linked table; 'ERR' on failure.
function CountTables($db) {
  $db.TableDefs.Refresh()
  $h = [ordered]@{}
  foreach ($td in $db.TableDefs) {
    $n = [string]$td.Name
    if (($td.Attributes -band 0x80000002) -ne 0 -or $n -match '^(MSys|USys|~)' -or $td.Connect) { continue }
    try {
      $rs = $db.OpenRecordset($n, 4)                                      # dbOpenSnapshot
      if ($rs.EOF) { $h[$n] = 0 } else { $rs.MoveLast(); $h[$n] = [int]$rs.RecordCount }
      $rs.Close()
    } catch { $h[$n] = 'ERR' }
  }
  $h
}

function Release($o) { if ($o) { try { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($o) } catch {} } }

$failed = 0
$files = Get-ChildItem -LiteralPath $Dir -File | Where-Object { $_.Extension -in '.mdb', '.accdb' } | Sort-Object Name
foreach ($src in $files) {
  $ok = $true
  $name = $src.Name
  "FILE $name"
  $db = $null
  try {
    "SHA256_IN " + (Get-FileHash $src.FullName -Algorithm SHA256).Hash
    $local = Join-Path $work $name
    Copy-Item $src.FullName $local -Force
    Set-ItemProperty $local -Name IsReadOnly -Value $false

    $db = $dbe.OpenDatabase($local, $true, $false)                        # exclusive, read-write
    $before = CountTables $db

    $target = $Table
    if (-not $target -and (Test-Path -LiteralPath ($src.FullName + '.table.txt'))) {
      $target = (Get-Content -LiteralPath ($src.FullName + '.table.txt') -TotalCount 1).Trim()
    }
    $expect = @{}
    foreach ($k in $before.Keys) { $expect[$k] = $before[$k] }
    if ($target) {
      $m = Mutate $db $target 0 $false
      "MUTATE $target inserted=$($m.inserted) deleted=$($m.deleted) error=$($m.error)"
      foreach ($k in $m.skipped.Keys) { "NOTE field $k left null: $($m.skipped[$k])" }
      if ($m.error -ne 'none') { $ok = $false }
      if ($expect[$target] -is [int]) { $expect[$target] += $m.inserted - $m.deleted }
    } else {
      "MUTATE - skipped (no -Table and no $name.table.txt)"
    }
    try { $db.Execute('DROP TABLE p1_probe', 128) } catch {}
    $db.Execute('CREATE TABLE p1_probe (id COUNTER PRIMARY KEY, t TEXT(255))', 128)
    $m = Mutate $db 'p1_probe' 200 $true
    "MUTATE p1_probe inserted=$($m.inserted) deleted=$($m.deleted) error=$($m.error)"
    if ($m.error -ne 'none') { $ok = $false }
    $expect['p1_probe'] = $m.inserted - $m.deleted
    $after = CountTables $db
    $db.Close(); Release $db; $db = $null

    $mdir = Join-Path $Dir 'mutated'
    New-Item -ItemType Directory $mdir -Force | Out-Null
    Copy-Item $local (Join-Path $mdir $name) -Force
    "SHA256_MUTATED " + (Get-FileHash $local -Algorithm SHA256).Hash

    $compact = Join-Path $work ('c_' + $name)
    $post = $null
    try {
      $dbe.CompactDatabase($local, $compact)
      $db = $dbe.OpenDatabase($compact, $false, $true)
      $post = CountTables $db
      $db.Close(); Release $db; $db = $null
      'COMPACT ok'
    } catch { 'COMPACT FAIL ' + $_.Exception.Message; $ok = $false }

    foreach ($k in $after.Keys) {
      $b = if ($before.Contains($k)) { $before[$k] } else { '-' }
      $c = if ($post -and $post.Contains($k)) { $post[$k] } else { '-' }
      "TABLE $k $b $($after[$k]) $c"
      if ($after[$k] -ne $expect[$k]) { "NOTE $k count after mutation $($after[$k]) != expected $($expect[$k])"; $ok = $false }
      if ($post -and $post[$k] -ne $after[$k]) { $ok = $false }
    }
  } catch {
    "ERROR " + $_.Exception.Message
    $ok = $false
  } finally {
    if ($db) { try { $db.Close() } catch {}; Release $db }
  }
  if ($ok) { 'RESULT PASS' } else { 'RESULT FAIL'; $failed++ }
}
if (-not $files) { 'ERROR no .mdb/.accdb files in ' + $Dir; $failed++ }
Release $dbe
exit ([int]($failed -gt 0))
