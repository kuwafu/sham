#!/usr/bin/env bash
set -euo pipefail

BASE="/tmp/sham-demo"
mkdir -p "$BASE"/{srv/lectures,mnt,cache}

touch "$BASE/srv/.vfs_root_marker"
cat <<'NOTE' > "$BASE/srv/lectures/note.md"
# SHAM v0.0.1 Live FUSE Demo
サーバーZFS(擬似)上の正本ファイルです。
NOTE
# クワイエット期間(3秒)を避けるためmtimeを少し過去にする
touch -d "10 seconds ago" "$BASE/srv/lectures/note.md"

cat <<TOML > "$BASE/config.demo.toml"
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
reconcile_interval_sec = 15
writeback_debounce_ms = 1500
quiet_period_sec = 3
delete_breaker_min_count = 10
delete_breaker_ratio = 0.05
orphan_tmp_gc_sec = 3600

[ipc]
socket_path = "$BASE/sham.sock"
trigger_bind = "127.0.0.1:9876"
TOML

echo "=== Starting shamd on $BASE/mnt (Server mock: $BASE/srv) ==="
echo "別ターミナルで試せるコマンド:"
echo "  ls -la $BASE/mnt/lectures"
echo "  cat $BASE/mnt/lectures/note.md"
echo "  echo 'edited from fuse' >> $BASE/mnt/lectures/note.md"
echo "  cargo run --bin shamctl -- status"
echo "  curl -X POST http://127.0.0.1:9876/trigger"
exec cargo run --bin shamd -- --config "$BASE/config.demo.toml"
