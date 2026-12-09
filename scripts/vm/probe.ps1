# Step-0 probe of the Access VM (docs/write-plan.md phase P0V): proves that
# DAO and Access automation work unattended before any VM-gated phase relies
# on them. Run from the Mac: scripts/vm/vmrun.sh scripts/vm/probe.ps1 <testdata-dir-in-VM>
# e.g. 'Z:\Documents\code\jetdb-write\testdata'. Prints one line per check.
param([Parameter(Mandatory)] [string] $Testdata)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$dir = 'C:\jetdb-vm\probe'
Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $dir -Force | Out-Null

function Check([string] $name, [scriptblock] $body) {
  try { "PASS  $name  " + (& $body) } catch { "FAIL  $name  " + $_.Exception.Message }
}

"INFO  64-bit process: " + [Environment]::Is64BitProcess
"INFO  Windows " + [Environment]::OSVersion.VersionString + " " + $env:PROCESSOR_ARCHITECTURE
$dbe = New-Object -ComObject DAO.DBEngine.120
"INFO  DAO " + $dbe.Version

$mdb = Join-Path $dir 'new.mdb'
$acc = Join-Path $dir 'new.accdb'
Check 'dao-create-jet4' {
  $db = $dbe.CreateDatabase($mdb, ';LANGID=0x0409;CP=1252;COUNTRY=0', 64)   # dbVersion40
  $db.Execute('CREATE TABLE t (id LONG PRIMARY KEY, s TEXT(50))')
  $db.Execute("INSERT INTO t VALUES (1, 'a')", 128)                         # dbFailOnError
  $db.Close(); $db = $dbe.OpenDatabase($mdb)
  "version=" + $db.Version; $db.Close()
}
Check 'dao-create-ace12' {
  $db = $dbe.CreateDatabase($acc, ';LANGID=0x0409;CP=1252;COUNTRY=0', 128)  # dbVersion120
  $db.Execute('CREATE TABLE t (id LONG PRIMARY KEY, s TEXT(50))')
  $db.Close(); $db = $dbe.OpenDatabase($acc)
  "version=" + $db.Version; $db.Close()
}
foreach ($f in 'V2003\testV2003.mdb', 'V2007\testV2007.accdb', 'V2010\testV2010.accdb', 'V2019\extDateTestV2019.accdb') {
  Check "dao-open $f" {
    $local = Join-Path $dir (Split-Path $f -Leaf)
    Copy-Item (Join-Path $Testdata $f) $local -Force
    $db = $dbe.OpenDatabase($local, $false, $true)
    "version=" + $db.Version + " tables=" + $db.TableDefs.Count; $db.Close()
  }
}

$app = New-Object -ComObject Access.Application
"INFO  Access " + $app.Version + " build " + $app.Build
try {
  # VBA and macros in opened files never run. Side effect: the file opens in
  # disabled mode, where DoCmd.RunSQL action queries are cancelled — mutate
  # through DAO (CurrentDb().Execute) instead.
  $app.AutomationSecurity = 3                                                # msoAutomationSecurityForceDisable
  $app.OpenCurrentDatabase($mdb)
  Check 'access-dao-mutation' { $app.CurrentDb().Execute("INSERT INTO t VALUES (2, 'b')", 128); "rows=2" }
  Check 'access-form-roundtrip' {
    $frm = $app.CreateForm(); $name = $frm.Name
    $app.DoCmd.Close(2, $name, 1)                                            # acForm, acSaveYes
    $txt = Join-Path $dir 'form.txt'; $txt2 = Join-Path $dir 'form2.txt'
    $app.SaveAsText(2, $name, $txt)
    $app.LoadFromText(2, 'Copy1', $txt)
    # Fields Access rewrites on every save or import; not content.
    $volatile = 'Checksum|GUID|NameMap|PrtMip|PrtDevMode|NoSaveCTIWhenDisabled'
    $app.SaveAsText(2, 'Copy1', $txt2)
    $a = Get-Content $txt | Where-Object { $_ -notmatch $volatile }
    $b = Get-Content $txt2 | Where-Object { $_ -notmatch $volatile }
    if (Compare-Object $a $b) { throw 'SaveAsText differs after LoadFromText' }
    "lines=" + $a.Count
  }
  $app.CloseCurrentDatabase()
} finally {
  $app.Quit()
  [void][Runtime.InteropServices.Marshal]::ReleaseComObject($app)
}
Check 'access-exited' {
  foreach ($i in 1..20) {
    $p = Get-Process MSACCESS -ErrorAction SilentlyContinue
    if (-not $p) { break }
    Start-Sleep 1
  }
  if ($p) { $p | Stop-Process -Force; throw 'Access still running 20 s after Quit; killed' }
  'no MSACCESS process'
}
