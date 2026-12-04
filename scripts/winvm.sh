#!/usr/bin/env bash
# Drive the Windows VM that builds, tests and runs vexdesk (the fork's
# Windows viewer). One checkout and one warm target folder live on the VM, so
# every session and every issue shares them.
#
#   scripts/winvm.sh sync               send the working tree (committed or not) to the VM
#   scripts/winvm.sh check              sync, then the Windows CI job's clippy and tests
#   scripts/winvm.sh build              sync, then a release build
#   scripts/winvm.sh install            build, then put it in place of the installed vexdesk.exe
#   scripts/winvm.sh sh '<cmd>'         run a cmd.exe command line on the VM
#   scripts/winvm.sh ps <file.ps1> [args...]    run a PowerShell script over ssh (no desktop)
#   scripts/winvm.sh desk <file.ps1> [args...]  run it in the signed-in desktop session
#                                       (windows, input, screenshots); prints its output.
#                                       A failed native command fails the job only if
#                                       the job ends `exit $LASTEXITCODE`; probe one
#                                       with stderr hidden inside cmd (`cmd /c "x 2>nul"`)
#   scripts/winvm.sh shot [out.png]     screenshot of the VM's desktop
#   scripts/winvm.sh pull <remote> <local>      copy files back (remote is home-relative)
#
# Set VEXDESK_VM=user@host. The key is ~/.ssh/vexdesk_vm (VEXDESK_VM_KEY to
# change it); on the VM it sits in C:\ProgramData\ssh\administrators_authorized_keys.
# Every command exits non-zero on failure: judge it by the exit code.
set -euo pipefail
shopt -s inherit_errexit
cd "$(dirname "$0")/.."

VM=${VEXDESK_VM:?set VEXDESK_VM=user@host for the Windows VM}
KEY=${VEXDESK_VM_KEY:-$HOME/.ssh/vexdesk_vm}
SOCK=/tmp/winvm-$(id -u)-%C
OPTS=(-i "$KEY" -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR
    -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new
    -o ControlMaster=auto -o "ControlPath=$SOCK" -o ControlPersist=30m)

# On the VM, under %USERPROFILE%.
CHECKOUT=vexdesk
TARGET='%USERPROFILE%\vexdesk-target'
WORK=winvm

vm() { ssh "${OPTS[@]}" "$VM" "$@" </dev/null; }
put() { scp -q "${OPTS[@]}" "$1" "$VM:$2" </dev/null; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# A commit of the working tree as it is (untracked files too, ignored ones
# not), so uncommitted work can be tested without committing it.
snapshot() {
    local index=$tmp/index tree
    cp "$(git rev-parse --git-path index)" "$index"
    GIT_INDEX_FILE=$index git add -A
    tree=$(GIT_INDEX_FILE=$index git write-tree)
    if [ "$tree" = "$(git rev-parse 'HEAD^{tree}')" ]; then
        git rev-parse HEAD
    else
        git commit-tree "$tree" -p HEAD -m "winvm: working tree of $(git rev-parse --short HEAD)"
    fi
}

sync() {
    local commit got
    commit=$(snapshot)
    git update-ref refs/winvm/sync "$commit"
    git bundle create -q "$tmp/sync.bundle" refs/winvm/sync
    vm "if not exist $WORK mkdir $WORK"
    put "$tmp/sync.bundle" "$WORK/sync.bundle"
    vm "if not exist $CHECKOUT\\.git git init -q $CHECKOUT" >/dev/null
    vm "cd $CHECKOUT && git fetch -q ..\\$WORK\\sync.bundle refs/winvm/sync && git checkout -q -f --detach FETCH_HEAD && git clean -q -fd"
    got=$(vm "cd $CHECKOUT && git rev-parse HEAD" | tr -d '\r')
    if [ "$got" != "$commit" ]; then
        echo "winvm: the VM is at $got, not $commit" >&2
        exit 1
    fi
    echo "winvm: VM at ${commit:0:7} ($(git log -1 --format=%s HEAD))"
}

cargo_vm() { vm "set CARGO_TARGET_DIR=$TARGET&& cd $CHECKOUT && $1"; }

# The Windows CI job's cargo steps, so this and CI cannot drift apart.
ci_steps() {
    sed -n '/^  windows:/,/^  [a-z]*:$/s/^ *- run: \(cargo .*\)/\1/p' .github/workflows/windows.yml |
        paste -sd'&' | sed 's/&/ \&\& /g'
}

build() { cargo_vm "cargo build -p vexdesk --release --locked"; }

install() {
    # A running vexdesk.exe cannot be overwritten but can be renamed; the
    # previous build stays as vexdesk.prev.exe. Tell the user not to reinstall
    # from the MSI or winget: that puts a release build back over this one.
    local ps=$tmp/install.ps1
    cat >"$ps" <<'EOF'
$ErrorActionPreference = 'Stop'
# Per-machine after 0.3.0 (#64); per-user before.
$dir = "$env:ProgramFiles\VexDesk"
if (-not (Test-Path $dir)) { $dir = "$env:LOCALAPPDATA\Programs\VexDesk" }
$new = "$env:USERPROFILE\vexdesk-target\release\vexdesk.exe"
$prev = "$dir\vexdesk.prev.exe"
$staged = "$dir\vexdesk.new.exe"
Copy-Item -Force $new $staged
$a = (Get-FileHash $new).Hash; $b = (Get-FileHash $staged).Hash
if ($a -ne $b) { throw "the copied exe does not match the build" }
if (Test-Path $prev) {
    try { Remove-Item $prev } catch { $prev = "$dir\vexdesk.prev-$(Get-Date -Format yyyyMMddHHmmss).exe" }
}
if (Test-Path "$dir\vexdesk.exe") { Rename-Item "$dir\vexdesk.exe" (Split-Path -Leaf $prev) }
try { Rename-Item $staged vexdesk.exe }
catch { if (Test-Path $prev) { Rename-Item $prev vexdesk.exe }; throw }
"installed $dir\vexdesk.exe sha256 $($b.Substring(0, 12))"
if (Get-Process vexdesk -ErrorAction SilentlyContinue) { "vexdesk is running the old build: restart it" }
EOF
    run_ps "$ps"
}

run_ps() {
    local file=$1
    shift
    vm "if not exist $WORK mkdir $WORK"
    put "$file" "$WORK/job.ps1"
    vm "powershell -NoProfile -ExecutionPolicy Bypass -File %USERPROFILE%\\$WORK\\job.ps1 $*"
}

# ssh sessions have no desktop. A scheduled task with /IT runs in the
# signed-in user's session instead; its output goes to desk-out.txt.
desk() {
    local file=$1 timeout=${WINVM_DESK_TIMEOUT:-180}
    shift
    vm "if not exist $WORK mkdir $WORK"
    put "$file" "$WORK/desk-job.ps1"
    printf '%s\n' "$@" >"$tmp/args.txt"
    put "$tmp/args.txt" "$WORK/desk-args.txt"
    cat >"$tmp/desk-run.ps1" <<'EOF'
$w = "$env:USERPROFILE\winvm"
Remove-Item -ErrorAction SilentlyContinue "$w\desk-done.txt"
$a = @(Get-Content "$w\desk-args.txt" | Where-Object { $_ -ne '' })
$ErrorActionPreference = 'Stop'
$global:LASTEXITCODE = 0
try { & "$w\desk-job.ps1" @a *> "$w\desk-out.txt"; $ok = $?; $code = if ($ok) { 0 } elseif ($LASTEXITCODE) { $LASTEXITCODE } else { 1 } }
catch { $_ | Out-File -Append "$w\desk-out.txt"; $code = 1 }
"$code" | Out-File "$w\desk-done.txt"
EOF
    put "$tmp/desk-run.ps1" "$WORK/desk-run.ps1"
    cat >"$tmp/desk-wait.ps1" <<EOF
\$w = "\$env:USERPROFILE\\winvm"
Remove-Item -ErrorAction SilentlyContinue "\$w\\desk-done.txt", "\$w\\desk-out.txt"
schtasks /Create /TN winvm-desk /SC ONCE /ST 23:59 /IT /F /TR "powershell -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File \$w\\desk-run.ps1" | Out-Null
schtasks /Run /TN winvm-desk | Out-Null
for (\$i = 0; \$i -lt $timeout -and -not (Test-Path "\$w\\desk-done.txt"); \$i++) { Start-Sleep 1 }
schtasks /Delete /TN winvm-desk /F | Out-Null
if (Test-Path "\$w\\desk-out.txt") { Get-Content "\$w\\desk-out.txt" }
if (-not (Test-Path "\$w\\desk-done.txt")) { "winvm: desk job still running after ${timeout}s"; exit 1 }
exit [int](Get-Content "\$w\\desk-done.txt")
EOF
    run_ps "$tmp/desk-wait.ps1"
}

shot() {
    local out=${1:-winvm-shot.png}
    cat >"$tmp/shot.ps1" <<'EOF'
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type 'using System.Runtime.InteropServices; public static class D { [DllImport("user32.dll")] public static extern bool SetProcessDPIAware(); }'
[D]::SetProcessDPIAware() | Out-Null
$b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
$bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
$bmp.Save("$env:USERPROFILE\winvm\shot.png")
EOF
    desk "$tmp/shot.ps1"
    scp -q "${OPTS[@]}" "$VM:$WORK/shot.png" "$out" </dev/null
    echo "winvm: $out"
}

cmd=${1:-}
shift || true
case $cmd in
sync) sync ;;
check)
    steps=$(ci_steps)
    [ -n "$steps" ] || { echo "winvm: no cargo steps found in windows.yml" >&2; exit 1; }
    sync
    cargo_vm "$steps"
    ;;
build)
    sync
    build
    ;;
install)
    sync
    build
    install
    ;;
sh) vm "$@" ;;
ps) run_ps "$@" ;;
desk) desk "$@" ;;
shot) shot "$@" ;;
pull) scp -q -r "${OPTS[@]}" "$VM:$1" "$2" </dev/null ;;
*)
    sed -n '2,/^set -e/p' "$0" | sed '$d; s/^# \{0,1\}//'
    exit 2
    ;;
esac
