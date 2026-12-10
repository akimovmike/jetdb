#!/usr/bin/env bash
# Runs a PowerShell script from this Mac inside the Windows VM that hosts MS
# Access (the write-support oracle, docs/write-plan.md phase P0V).
#
#   scripts/vm/vmrun.sh <script.ps1> [args...]
#
# Needs Parallels Desktop Pro/Business (`prlctl exec`) and a logged-in user in
# the VM. The script must live under the Mac home folder, which Parallels
# shares into the VM as Z: (paths are mapped, so no length limit applies as
# with -EncodedCommand). Access 2010 is 32-bit, so the script runs in 32-bit
# PowerShell: its COM classes (DAO.DBEngine.120, Access.Application) are not
# visible to 64-bit processes. prlctl returns output only when the command
# exits. VM console output uses the OEM code page (cp866 on a Russian-locale
# Windows) and is converted to UTF-8. Override with JETDB_VM,
# JETDB_VM_HOME_DRIVE, JETDB_VM_CODEPAGE.
set -eu -o pipefail
VM=${JETDB_VM:-Windows 11}
DRIVE=${JETDB_VM_HOME_DRIVE:-Z:}
CP=${JETDB_VM_CODEPAGE:-cp866}
script=$(cd "$(dirname "${1:?usage: vmrun.sh <script.ps1> [args...]}")" && pwd)/$(basename "$1")
shift
case $script in
  "$HOME"/*) ;;
  *) echo "vmrun: $script is not under $HOME (not visible in the VM)" >&2; exit 2 ;;
esac
win=$DRIVE$(printf '%s' "${script#"$HOME"}" | tr / '\\')
prlctl exec "$VM" --current-user 'C:\Windows\SysWOW64\WindowsPowerShell\v1.0\powershell.exe' \
  -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$win" "$@" 2>&1 |
  python3 -c '
import re, sys
for raw in sys.stdin.buffer:
    line = raw.decode(sys.argv[1], "replace").rstrip()
    if line.startswith("#< CLIXML"):
        continue
    line = re.sub(r"<Objs.*", "", line)
    if line:
        print(line, flush=True)' "$CP"
