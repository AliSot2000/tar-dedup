#!/usr/bin/env bash
# Sync this working tree to the test VM, build the tool, and run the full suite.
#
# The VM is expected to be Fedora/btrfs/SELinux with the dependencies installed by
# scripts/vm-setup.sh. Test stdout/stderr is kept in a remote stage (default
# /home/testuser/.tar-dedup-vm/logs); only the newest MAX_LOGS captures are kept.
#
# CPU-bound work uses all CPU_JOBS/TEST_THREADS. The sparse-cp 1 GiB tests are
# I/O-heavy, so they run separately with SPARSE_TEST_THREADS (default 1).
#
# Env:
#   VM_HOST               ssh destination       (default: testuser@192.168.56.102)
#   VM_KEY                ssh identity file     (default: ~/.ssh/tar-dedup-vm)
#   VM_REPO               remote checkout       (default: /home/testuser/tar-dedup)
#   VM_STAGE              remote stage          (default: <repo parent>/.tar-dedup-vm)
#   CPU_JOBS              cargo build jobs      (default: 16)
#   TEST_THREADS          CPU test threads      (default: 16)
#   SPARSE_TEST_THREADS   sparse-cp threads     (default: 1)
#   TEST_FEATURES         lib test features     (default: tar-dedup-lib/test-all)
#   MAX_LOGS              remote captures kept  (default: 100)
#   PULL_LOGS             pull latest log       (default: 0; --pull-logs sets 1)
#   PULL_DIR              local log directory   (default: <repo>/target/vm-test-logs)
set -euo pipefail

usage() {
    sed -n '2,29p' "$0" | sed 's/^# \{0,1\}//'
}

PULL_LOGS="${PULL_LOGS:-0}"
for arg in "$@"; do
    case "$arg" in
        --pull-logs) PULL_LOGS=1 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown argument: $arg" >&2; usage >&2; exit 2 ;;
    esac
done

LOCAL_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VM_HOST="${VM_HOST:-testuser@192.168.56.102}"
VM_KEY="${VM_KEY:-$HOME/.ssh/tar-dedup-vm}"
VM_REPO="${VM_REPO:-/home/testuser/tar-dedup}"
VM_STAGE="${VM_STAGE:-$(dirname "$VM_REPO")/.tar-dedup-vm}"
CPU_JOBS="${CPU_JOBS:-16}"
TEST_THREADS="${TEST_THREADS:-16}"
SPARSE_TEST_THREADS="${SPARSE_TEST_THREADS:-1}"
TEST_FEATURES="${TEST_FEATURES:-tar-dedup-lib/test-all}"
MAX_LOGS="${MAX_LOGS:-100}"
PULL_DIR="${PULL_DIR:-$LOCAL_ROOT/target/vm-test-logs}"

RUN_ID="$(date -u +%Y%m%dT%H%M%SZ)-$$"
REMOTE_LOG="$VM_STAGE/logs/$RUN_ID.log"
REMOTE_TMP="$VM_STAGE/tmp/$RUN_ID"

SSH_OPTS=(
    -o BatchMode=yes
    -o IdentitiesOnly=yes
    -o PreferredAuthentications=publickey
    -o StrictHostKeyChecking=accept-new
    -o ConnectTimeout=10
    -i "$VM_KEY"
)
RSYNC_RSH="ssh -o BatchMode=yes -o IdentitiesOnly=yes -o PreferredAuthentications=publickey -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 -i $VM_KEY"

vm_ssh() {
    ssh "${SSH_OPTS[@]}" "$VM_HOST" "$@"
}

run_remote() {
    local label="$1" cmd="$2"
    printf '\n==> %s\n' "$label"
    if ! vm_ssh "set -o pipefail; \
        export PATH=\"\$HOME/.cargo/bin:\$PATH\" TMPDIR='$REMOTE_TMP'; \
        cd '$VM_REPO'; \
        printf '\\n=== %s ===\\n' '$label' | tee -a '$REMOTE_LOG'; \
        { $cmd ; } 2>&1 | tee -a '$REMOTE_LOG'"; then
        printf '==> %s FAILED\n' "$label" >&2
        return 1
    fi
}

printf '==> syncing %s -> %s:%s\n' "$LOCAL_ROOT" "$VM_HOST" "$VM_REPO"
vm_ssh "mkdir -p '$VM_REPO' '$VM_STAGE/logs' '$REMOTE_TMP'"
env -u LD_LIBRARY_PATH rsync -az --delete -e "$RSYNC_RSH" \
    --exclude target \
    --exclude .git \
    --exclude mnt \
    --exclude graphify-out \
    --exclude benchmarks/ \
    "$LOCAL_ROOT/" "$VM_HOST:$VM_REPO/"

vm_ssh "set -e; \
    chmod 700 '$VM_STAGE' '$REMOTE_TMP'; \
    find '$VM_STAGE/logs' -maxdepth 1 -type f -name '*.log' \
        -printf '%T@ %p\n' 2>/dev/null | sort -nr \
        | tail -n +$((MAX_LOGS + 1)) | cut -d' ' -f2- | xargs -r rm -f; \
    : > '$REMOTE_LOG'"

status=0
run_remote "build tar-dedup (jobs=$CPU_JOBS)" \
    "cargo build -p tar-dedup --jobs $CPU_JOBS" || status=$?

if [ "$status" -eq 0 ]; then
    run_remote "test workspace (threads=$TEST_THREADS)" \
        "cargo test --workspace --exclude sparse-cp --features $TEST_FEATURES -- \
         --test-threads=$TEST_THREADS" || status=$?
fi
if [ "$status" -eq 0 ]; then
    run_remote "test sparse-cp (threads=$SPARSE_TEST_THREADS)" \
        "cargo test -p sparse-cp -- --test-threads=$SPARSE_TEST_THREADS" || status=$?
fi

vm_ssh "printf '\\nrun finished at %s status=%s log=%s\\n' \
    \"\$(date -u +%Y-%m-%dT%H:%M:%SZ)\" '$status' '$REMOTE_LOG' \
    | tee -a '$REMOTE_LOG'" >/dev/null

if [ "$PULL_LOGS" = 1 ]; then
    mkdir -p "$PULL_DIR"
    scp "${SSH_OPTS[@]}" "$VM_HOST:$REMOTE_LOG" "$PULL_DIR/"
    printf '==> pulled log to %s/%s\n' "$PULL_DIR" "${REMOTE_LOG##*/}"
fi

vm_ssh "chmod -R u+rwx '$REMOTE_TMP' 2>/dev/null; rm -rf '$REMOTE_TMP'" || true

if [ "$status" -eq 0 ]; then
    printf '==> all tests passed on %s\n' "$VM_HOST"
else
    printf '==> tests FAILED on %s (exit %s)\n' "$VM_HOST" "$status" >&2
fi
printf '==> remote log: %s:%s\n' "$VM_HOST" "$REMOTE_LOG"
exit "$status"
