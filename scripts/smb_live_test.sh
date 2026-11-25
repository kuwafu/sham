#!/usr/bin/env bash
set -euo pipefail

BASE="/tmp/sham-smb-live"
rm -rf "$BASE"
mkdir -p "$BASE"/{share/lectures,mnt,cache,smb/{private,lock,state,cache,run,log}}

touch "$BASE/share/.vfs_root_marker"
echo "hello from real smbd SMB3!" > "$BASE/share/lectures/real.md"
touch -d "10 seconds ago" "$BASE/share/lectures/real.md"

cat <<SMBCONF > "$BASE/smb/smb.conf"
[global]
    workgroup = WORKGROUP
    netbios name = SHAMTEST
    server min protocol = SMB3
    interfaces = 127.0.0.1
    bind interfaces only = yes
    smb ports = 4445
    security = user
    map to guest = Bad User
    guest account = $(whoami)
    private dir = $BASE/smb/private
    lock directory = $BASE/smb/lock
    state directory = $BASE/smb/state
    cache directory = $BASE/smb/cache
    pid directory = $BASE/smb/run
    ncalrpc dir = $BASE/smb/run/ncalrpc
    log file = $BASE/smb/log/smbd.log
    log level = 2
    load printers = no
    disable spoolss = yes

[shamtest]
    path = $BASE/share
    browseable = yes
    read only = no
    guest ok = yes
    writable = yes
    nt acl support = no
    create mask = 0644
    directory mask = 0755
    follow symlinks = no
    vfs objects = recycle
    recycle:repository = .recycle
    recycle:keeptree = yes
SMBCONF

cat <<TOML > "$BASE/config.toml"
[remote]
host = "127.0.0.1"
port = 4445
share = "shamtest"
username = "guest"
sentinel_file = ".vfs_root_marker"
probe_timeout_ms = 500

[local]
mount_point = "$BASE/mnt"
cache_dir = "$BASE/cache"
db_path = "$BASE/cache/state.db"
min_free_gb = 1

[sync]
reconcile_interval_sec = 30
writeback_debounce_ms = 500
quiet_period_sec = 3
delete_breaker_min_count = 10
delete_breaker_ratio = 0.05
orphan_tmp_gc_sec = 3600

[ipc]
socket_path = "$BASE/sham.sock"
trigger_bind = "127.0.0.1:29876"
TOML

cleanup() {
  set +e
  [[ -n "${SHAMD_PID:-}" ]] && kill -INT "$SHAMD_PID" 2>/dev/null && wait "$SHAMD_PID" 2>/dev/null
  [[ -n "${SMBD_PID:-}" ]] && kill -TERM "$SMBD_PID" 2>/dev/null && wait "$SMBD_PID" 2>/dev/null
  fusermount3 -uz "$BASE/mnt" 2>/dev/null || true
}
trap cleanup EXIT

echo "[1/4] 本物 smbd (SMB3 / 127.0.0.1:4445) を一時起動..."
smbd --foreground --no-process-group --configfile="$BASE/smb/smb.conf" > "$BASE/smb/smbd.stdout" 2>&1 &
SMBD_PID=$!

for _ in $(seq 1 30); do
  if (echo > /dev/tcp/127.0.0.1/4445) 2>/dev/null; then break; fi
  sleep 0.1
done

echo "[2/4] shamd を本番 SMB3 バックエンドで起動..."
./target/debug/shamd --config "$BASE/config.toml" > "$BASE/shamd.log" 2>&1 &
SHAMD_PID=$!

for _ in $(seq 1 40); do
  [[ -S "$BASE/sham.sock" ]] && break
  sleep 0.1
done

echo "[3/4] 本物 SMB3 経由 Hydrate & 2段階アトミック書戻し検証..."
grep -q "hello from real smbd SMB3!" "$BASE/mnt/lectures/real.md"
echo "written via real SMB3 ReplaceIfExists!" >> "$BASE/mnt/lectures/real.md"
sleep 1.5
grep -q "written via real SMB3 ReplaceIfExists!" "$BASE/share/lectures/real.md"

echo "[4/4] サーバー側直接作成 -> POST /trigger -> FUSE側即時反映検証..."
echo "pushed from zfs script" > "$BASE/share/lectures/pushed.md"
touch -d "10 seconds ago" "$BASE/share/lectures/pushed.md"
curl -s -X POST http://127.0.0.1:29876/trigger | grep -q '"added":1'
grep -q "pushed from zfs script" "$BASE/mnt/lectures/pushed.md"

echo "=== REAL SMB3 LIVE E2E TEST PASSED! ==="
