#!/usr/bin/env bash
set -euo pipefail

BASE="/tmp/sham-chaos"
rm -rf "$BASE"
mkdir -p "$BASE"/{srv/docs,mnt,cache}

touch "$BASE/srv/.vfs_root_marker"
for i in $(seq -w 1 12); do
  echo "server doc $i" > "$BASE/srv/docs/f_${i}.txt"
  touch -d "10 seconds ago" "$BASE/srv/docs/f_${i}.txt"
done

cat <<TOML > "$BASE/config.toml"
[remote]
host = "127.0.0.1"
port = 445
share = "mock"
sentinel_file = ".vfs_root_marker"
probe_timeout_ms = 500
mock_root = "$BASE/srv"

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
trigger_bind = "127.0.0.1:19876"
TOML

SHAMD="./target/debug/shamd"
SHAMCTL="./target/debug/shamctl"
WATCH_LOG="$BASE/watch.ndjson"
DAEMON_LOG="$BASE/shamd.log"

cleanup() {
  set +e
  [[ -n "${WATCH_PID:-}" ]] && kill "$WATCH_PID" 2>/dev/null
  [[ -n "${SHAMD_PID:-}" ]] && kill -INT "$SHAMD_PID" 2>/dev/null && wait "$SHAMD_PID" 2>/dev/null
  fusermount3 -uz "$BASE/mnt" 2>/dev/null || true
}
trap cleanup EXIT

"$SHAMD" --config "$BASE/config.toml" > "$DAEMON_LOG" 2>&1 &
SHAMD_PID=$!

for _ in $(seq 1 30); do
  [[ -S "$BASE/sham.sock" ]] && break
  sleep 0.1
done

"$SHAMCTL" --socket "$BASE/sham.sock" watch > "$WATCH_LOG" 2>&1 &
WATCH_PID=$!
sleep 0.2

echo "[1/4] Hydrate & 正常書戻しテスト..."
cat "$BASE/mnt/docs/f_01.txt" > /dev/null
echo "online edit" >> "$BASE/mnt/docs/f_01.txt"
sleep 1.2
grep -q "online edit" "$BASE/srv/docs/f_01.txt"

echo "[2/4] 半死にオフライン検知 -> オフライン中編集 -> 復帰時Dirty自動再送テスト..."
touch "$BASE/srv/.simulate_offline"
sleep 1.5
"$SHAMCTL" --socket "$BASE/sham.sock" --json status | grep -q '"online":false'

echo "offline queued edit" >> "$BASE/mnt/docs/f_01.txt"
sleep 1.0
# オフライン中なのでまだサーバーには反映されていないはず
if grep -q "offline queued edit" "$BASE/srv/docs/f_01.txt"; then
  echo "ERROR: wrote to server while offline!"; exit 1
fi

rm -f "$BASE/srv/.simulate_offline"
sleep 3.0
# 復帰検知でオンラインに戻り、Dirtyが自動再送されていること
"$SHAMCTL" --socket "$BASE/sham.sock" --json status | grep -q '"online":true'
grep -q "offline queued edit" "$BASE/srv/docs/f_01.txt"

echo "[3/4] 大量削除サーキットブレーカー発動 & approve-delete 解除テスト..."
rm -f "$BASE/srv/docs/f_02.txt" "$BASE/srv/docs/f_03.txt" "$BASE/srv/docs/f_04.txt"
curl -s -o /dev/null -w "%{http_code}" -X POST http://127.0.0.1:19876/trigger | grep -q "500"
"$SHAMCTL" --socket "$BASE/sham.sock" --json status | grep -q '"circuit_breaker_tripped":true'
"$SHAMCTL" --socket "$BASE/sham.sock" --json approve-delete | grep -q '"deleted":3'
"$SHAMCTL" --socket "$BASE/sham.sock" --json status | grep -q '"circuit_breaker_tripped":false'

echo "[4/4] watch --json (NDJSON) イベント検証..."
cat "$WATCH_LOG"
grep -q '"event":"Hydrated"' "$WATCH_LOG"
grep -q '"event":"Synced"' "$WATCH_LOG"
grep -q '"event":"Offline"' "$WATCH_LOG"
grep -q '"event":"Online"' "$WATCH_LOG"
grep -q '"event":"CircuitBreakerTripped"' "$WATCH_LOG"

echo "=== ALL CHAOS TESTS PASSED! ==="
