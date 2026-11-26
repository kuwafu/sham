$ErrorActionPreference = "Stop"

$Base = Join-Path $env:TEMP "sham-win-demo"
$Srv  = Join-Path $Base "srv"
$Mnt  = Join-Path $Base "SyncRoot"
$Cache = Join-Path $Base "cache"

if (Test-Path $Base) { Remove-Item -Recurse -Force $Base }
New-Item -ItemType Directory -Force -Path (Join-Path $Srv "notes"), $Mnt, $Cache | Out-Null

New-Item -ItemType File -Force -Path (Join-Path $Srv ".vfs_root_marker") | Out-Null
$sample = Join-Path $Srv "notes\hello.txt"
Set-Content -Path $sample -Value "Hello from SHAM Windows cfapi!" -Encoding UTF8
(Get-Item $sample).LastWriteTime = (Get-Date).AddSeconds(-15)

$cfgPath = Join-Path $Base "config.toml"
@"
[remote]
host = "127.0.0.1"
port = 445
share = "mock"
sentinel_file = ".vfs_root_marker"
probe_timeout_ms = 500
mock_root = "$($Srv.Replace('\', '\\'))"

[local]
mount_point = "$($Mnt.Replace('\', '\\'))"
cache_dir = "$($Cache.Replace('\', '\\'))"
db_path = "$((Join-Path $Cache 'state.db').Replace('\', '\\'))"
min_free_gb = 1

[sync]
reconcile_interval_sec = 30
writeback_debounce_ms = 800
quiet_period_sec = 3
delete_breaker_min_count = 10
delete_breaker_ratio = 0.05
orphan_tmp_gc_sec = 3600

[ipc]
socket_path = "\\\\.\\pipe\\sham"
trigger_bind = "127.0.0.1:19876"
"@ | Set-Content -Path $cfgPath -Encoding UTF8

Write-Host "=== Config generated at $cfgPath ==="
Write-Host "SyncRoot (open in Explorer): $Mnt"
Write-Host "Mock Server (source): $Srv"
Write-Host "In another terminal: .\target\debug\shamctl.exe status / watch / pin notes/hello.txt"
Write-Host "Running shamd.exe... Press Ctrl+C to unmount cleanly."

& ".\target\debug\shamd.exe" --config $cfgPath
