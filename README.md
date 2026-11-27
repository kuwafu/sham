# SHAM (SMB Hydrated Atomic Mount)

Pure Rust のユーザー空間 SMB2/3.1.1 クライアントと、OS ネイティブの薄い VFS アダプタ（Windows `cfapi` / Linux `FUSE`）を組み合わせた、オンデマンド同期ストレージクライアントです。

サーバー側の生ディレクトリ（ZFS 等）を唯一の正本（Single Source of Truth）とし、クライアント側は揮発キャッシュ＋SQLite 状態機械として振る舞うことで、ローカル容量の節約・オフライン編集・データ消失防止を両立します。

![SHAM Architecture](docs/architecture.svg)

## 設計思想・安全機構

- **正本の一元化と薄いクライアント**
  - サーバー側 SMB 共有の通常ディレクトリをそのまま正本とします（専用メタデータ DB や独自オブジェクト格納を持たないため、サーバー側での直接編集・ZFS スナップショット運用とそのまま共存可能）。
  - OS のカーネル `mount.cifs` を使わず、`smb2` クレートを専用 OS スレッド (`sham-smb-worker`) に隔離した Pure Rust ユーザー空間 SMB 通信を採用。操作前の短時間 TCP プローブ＋指数バックオフ（1秒 → 最大60秒）により、Tailscale 等の瞬断で OS の VFS がハングするのを防ぎます。
  - 同期ロジックの大半を `crates/sync-core` に集約し、`vfs-win` (`cfapi` / `cldflt.sys`) と `vfs-linux` (`fuser`) は OS 境界の薄いアダプタに徹しています。
- **`.vfs_root_marker` センチネル**
  - `reconcile` 開始時に必ずサーバー共有ルートの `.vfs_root_marker`（設定変更可）を検証します。ZFS 未マウントや共有設定ミス等で空ディレクトリが見えた場合、即座に同期を中断して誤削除の連鎖を防ぎます。
- **二層ゴミ箱 (`SHAM_trash` + `.recycle/`)**
  - **第1層（クライアント側 `SHAM_trash`）**: キャッシュ済みファイルがリモート起因で削除された際（Route A）、および Windows でのローカル削除・SyncRoot 外移動時（Route B）に、元の相対パス構造を保ったまま `SHAM_trash` へコピー退避します。退避ファイルには読み取り専用属性を付与し、同名衝突時は `.deleted_YYYYMMDD_HHMMSS` を付与、既定 30 日経過後に自動 GC します。
  - **第2層（サーバー側 `.recycle/`）**: 未キャッシュ（0 バイトプレースホルダー）ファイルの削除や Linux FUSE の直接削除（`unlink`/`rmdir`）を含め、SMB 経由の削除はサーバー側 Samba の `vfs_recycle` モジュールで `.recycle/` に保護する構成を前提とします。`.recycle` はクライアント側 `IgnoreMatcher` で同期対象から除外されます。
- **大量削除サーキットブレーカー**
  - `reconcile` でキャッシュ済みファイルの削除候補が `delete_breaker_min_count`（既定 10 件）以上、または `delete_breaker_ratio`（既定 5%、母数 5 件以上）以上に達すると同期を自動停止し、OS 通知（Windows Toast / Linux `notify-send`）を送出します。内容確認後、`shamctl approve-delete` で明示承認して再開できます。
- **2段階 `stat` アトミック書き戻し & `.conflict` 退避**
  - ローカル変更（`Dirty`）はデバウンス後に `fsync` → 事前 `stat` → `.tmp_sync_<uuid>` へストリーミングアップロード → `rename` 直前の再 `stat`（TOCTOU 検知）を実施します。
  - ベースラインまたは事前 `stat` と不整合があれば、上書きせず `name (conflict_<stamp>_<id>).ext` として退避し、元パスはサーバー正本を尊重します。一致した場合のみ `rename_atomic` で確定置換し、サーバー確定の `mtime` / `size` で SQLite を更新します。
- **SQLite WAL 状態機械 & Nuke and Rebuild**
  - `Placeholder / Clean / Dirty / Syncing / PendingDehydrate` の 5 状態を SQLite（WAL モード）で管理します。電源断等で `Syncing` が残留した場合は起動時に自動で `Dirty` へロールバックして再同期します。
  - 万一ローカル DB が破損した場合でも、`shamctl nuke-rebuild` により未同期データ（DB 破損時はキャッシュ実体全体）を `cache_dir/salvage_<timestamp>/` へ退避したうえで DB を安全に再構築できます。
- **Hydration 制御・空き容量ガード**
  - Windows `cfapi` では `SearchIndexer.exe` や `MsMpEng.exe`、Explorer の低優先度サムネイル生成によるバックグラウンド読み出しを遮断し、Hydration Storm を防止します。
  - ダウンロード前に空き容量が `min_free_gb` 未満となる場合は、非 Pin の `Clean` キャッシュを LRU 順で自動パージします（`pin` 済みファイルは LRU 保護対象）。

---

## クイックスタート

### サーバー側の事前準備（共通）

1. SMB 共有ルート直下に空のセンチネルファイルを配置します（既定名: `.vfs_root_marker`）。
   ```bash
   touch /path/to/zfs-share/.vfs_root_marker
   ```
2. サーバー側 Samba の該当共有セクションで `vfs_recycle`（`.recycle/`）を有効化することを強く推奨します。

### Windows (`cfapi` / GUI ウィザード)

1. [GitHub Releases (`kuwafu/sham`)](https://github.com/kuwafu/sham/releases) から `sham-vX.Y.Z-windows-x86_64.zip`（および検証用の `SHA256SUMS.txt`）をダウンロードして展開します。
2. 展開フォルダ内の **`install.bat`** を実行すると、GUI セットアップウィザード（`setup.ps1`）が起動します。
   - **新規インストール / 再設定モード**:
     - SMB 接続先（Host / Port / Share / Username / Password）とローカルフォルダ（Mount Dir 既定 `%USERPROFILE%\SHAM`、Trash Dir 既定 `%USERPROFILE%\SHAM_trash`）を設定します。
     - `C:\dev\sham` へバイナリと `config.smb.toml` を配置し、ユーザー環境変数 `SHAM_SMB_PASSWORD`・ユーザー `PATH`・ログオン時自動起動タスク（タスクスケジューラ `SHAM-Daemon`）を登録して起動します。
   - **バイナリのみ上書き更新モード（既存設定検出時）**:
     - `C:\dev\sham\config.smb.toml` が既に存在する場合、既定で「既存の設定を維持したままバイナリのみ上書き更新する（推奨）」が選択されます。稼働中の `shamd` を IPC 経由で停止し、設定と環境変数を変更せずに `shamd.exe` / `shamctl.exe` を入れ替えて再起動します。
3. **アンインストール**: `C:\dev\sham\uninstall.bat` を実行すると、常駐タスク・環境変数・プログラムファイルを削除します（マウント先および `SHAM_trash` 内のユーザーデータは残ります）。

### Linux (`FUSE` / `systemd --user`)

1. [GitHub Releases (`kuwafu/sham`)](https://github.com/kuwafu/sham/releases) から `sham-vX.Y.Z-linux-x86_64.tar.gz`（musl 静的リンクバイナリ・`shamd.service`・`config.example.toml` 同梱）を取得して展開します。
2. バイナリと設定ファイルを配置します（要 `fuse3` / `fusermount3`）。
   ```bash
   tar xzf sham-v1.0.1-linux-x86_64.tar.gz
   install -Dm755 shamd shamctl -t ~/.local/bin/
   install -Dm600 config.example.toml ~/.config/sham/config.toml
   mkdir -p ~/CloudDrive ~/.config/systemd/user
   cp shamd.service ~/.config/systemd/user/shamd.service
   ```
3. `~/.config/sham/config.toml` を環境に合わせて編集します（`[remote]` の接続先、`[local].mount_point` を `shamd.service` の `ExecStopPost` と一致させる、等）。
4. `SHAM_SMB_PASSWORD` を systemd ユーザー環境へ渡すドロップイン等を設定し、サービスを有効化・起動します。
   ```bash
   mkdir -p ~/.config/systemd/user/shamd.service.d
   cat <<'EOF' > ~/.config/systemd/user/shamd.service.d/env.conf
   [Service]
   Environment="SHAM_SMB_PASSWORD=your-smb-password"
   EOF
   chmod 600 ~/.config/systemd/user/shamd.service.d/env.conf

   systemctl --user daemon-reload
   systemctl --user enable --now shamd
   ```
   > 既定の `packaging/shamd.service` は `ExecStart=%h/.local/bin/shamd --config %h/.config/sham/config.toml`、停止時アンマウントに `ExecStopPost=-/usr/bin/fusermount3 -uz %h/CloudDrive` を指定しています。マウント先を変更した場合はサービスファイル側も合わせて調整してください。

---

## 主な CLI コマンド (`shamctl`)

`shamctl` は `shamd` と JSON-lines over IPC（Linux: Unix ドメインソケット / Windows: Named Pipe）で通信します。

### グローバルオプション

| オプション | 環境変数 | 説明 |
|---|---|---|
| `--socket <PATH>` | `SHAM_SOCKET` | `shamd` の IPC パス（既定: Unix `/tmp/sham-demo/sham.sock`、Windows `\\.\pipe\sham`） |
| `--json` | — | 応答を整形なしの生 JSON（1 行）で出力 |
| `-V`, `--version` | — | バージョン表示 |

> Linux で `config.toml` の `ipc.socket_path` に `/run/user/1000/sham.sock` 等を指定している場合は、シェル環境変数 `SHAM_SOCKET` を合わせて設定すると毎回 `--socket` を指定せずに済みます。

### サブコマンド一覧

| コマンド | 説明 |
|---|---|
| `shamctl status` | バージョン・オンライン状態・総エントリ数・`Dirty` / `Syncing` / `Pinned` / `PendingDelete` 件数・サーキットブレーカー状態を取得 |
| `shamctl reconcile [--dry-run]` | リモートとの差分照合を即時実行（`--dry-run` で変更を適用せず予定件数のみ確認） |
| `shamctl pin <PATH>` | 指定ファイルを Pin 留めし、即時 Hydrate（LRU パージ対象外・リモート更新時は自動で裏再ダウンロード） |
| `shamctl unpin <PATH>` | 指定ファイルの Pin 留めを解除 |
| `shamctl hydrate <PATH>` | 指定ファイルをオンデマンドでローカルキャッシュへダウンロード |
| `shamctl dehydrate <PATH>` | `Clean` なキャッシュ実体を解放して `Placeholder` へ戻す（オープン中・Hold 中は `PendingDehydrate` 予約） |
| `shamctl hold <PATH>` | 指定パスをロックし、Dehydrate や削除・リネームを抑止 |
| `shamctl release-hold <PATH>` | `hold` ロックを解除 |
| `shamctl watch` | デーモン内部イベント（`Online` / `Offline` / `Reconciled` / `Hydrated` / `Synced` / `ConflictDetected` / `CircuitBreakerTripped` / `SentinelMissing`）を JSON ストリームで購読 |
| `shamctl approve-delete` | 大量削除サーキットブレーカー発動後、削除を承認して `reconcile` を実行 |
| `shamctl nuke-rebuild` | 未同期キャッシュを `cache_dir/salvage_<timestamp>/` へ退避し、SQLite DB をまっさらな状態から再構築 |
| `shamctl shutdown` | `shamd` へグレースフル停止を要求（VFS 切断 → ワーカー停止 → SQLite WAL チェックポイント） |
| `shamctl update [--check] [--force]` | GitHub Releases (`kuwafu/sham`) から最新リリースを取得し、`SHA256SUMS.txt` 検証後に稼働中の `shamd` を停止・バイナリ置換・サービス自動再起動（Windows: `schtasks` / Linux: `systemctl --user`）を実行。`--check` で確認のみ、`--force` で同一バージョンでも強制再適用 |

### `shamd` 起動オプション

```bash
shamd --config <PATH> [--foreground]
```

- `-c`, `--config <PATH>`: 設定ファイルパス（既定: `config.toml`）
- `--foreground`: デバッグ用にコンソール出力を有効化してフォアグラウンド実行（Windows の非デバッグビルドは通常 `windows_subsystem = "windows"` のバックグラウンド動作）

---

## 設定ファイルと環境変数

`config.example.toml` をベースにした設定例です。各セクションには `#[serde(default)]` が適用されているため、省略した項目は既定値で補完されます（旧バージョン設定との後方互換）。

```toml
[remote]
host = "100.x.y.z"
port = 445
share = "zfs-share"
username = "your-username"
password_env = "SHAM_SMB_PASSWORD"
sentinel_file = ".vfs_root_marker"
probe_timeout_ms = 500
# mock_root = "/tmp/mock-remote"   # 開発検証用: 指定時は SMB の代わりにローカルディレクトリを使用

[local]
mount_point = "/mnt/sham"
cache_dir = "/var/tmp/sham-cache"
db_path = "/var/tmp/sham-cache/state.db"
min_free_gb = 10
# trash_dir = "/mnt/sham_trash"    # 省略時は <mount_point>_trash
# trash_retention_days = 30        # SHAM_trash の保持日数（0 で自動 GC 無効）
# log_dir = "/var/tmp/logs"        # 省略時は cache_dir の親ディレクトリ配下 logs/（日次ローテ・7日保持）

[sync]
reconcile_interval_sec = 30
writeback_debounce_ms = 2500
quiet_period_sec = 3
delete_breaker_min_count = 10
delete_breaker_ratio = 0.05
orphan_tmp_gc_sec = 3600

[ipc]
socket_path = "/run/user/1000/sham.sock"  # Windows 既定: \\.\pipe\sham
trigger_bind = "100.x.y.z:9876"           # Push トリガー用 HTTP エンドポイント (POST /trigger)
```

### 環境変数

| 変数名 | 対象 | 説明 |
|---|---|---|
| `SHAM_SMB_PASSWORD` | `shamd` | SMB 認証パスワード（`[remote].password_env` で参照する変数名を変更可能。未設定・空の場合はパスワードなし） |
| `SHAM_SOCKET` | `shamctl` | IPC 接続先ソケット／Named Pipe パスの既定値上書き |
| `RUST_LOG` | `shamd` | ログレベルフィルタ（例: `info`, `debug`。未指定時は `info`） |
| `SHAM_UPDATE_API_URL` | `shamctl update` | リリース確認用 API URL の差し替え（検証・プロキシ環境向け） |

### デフォルト除外ディレクトリ

クライアントの同期処理では、誤配置による大量ファイル同期やゴミ箱の逆流を防ぐため、以下のディレクトリ名を既定で除外します（`IgnoreMatcher`）：

`.git` / `target` / `node_modules` / `__pycache__` / `.venv` / `.recycle`

---

## ワークスペース構成とビルド方法

### クレート構成 (`crates/*`)

| クレート | 生成バイナリ | 役割 |
|---|---|---|
| `crates/sync-core` | — (lib) | 同期エンジン本体（SQLite WAL・状態機械・`PathLockManager`・Reconcile・Hydrate・2段階 `stat` 書き戻し・`SHAM_trash`・`nuke_and_rebuild`・ファイル名サニタイズ・除外判定） |
| `crates/remote-smb` | — (lib) | `smb2` ベースの Pure Rust SMB2/3.1.1 クライアント（専用 OS スレッド隔離）、TCP プローブ & 指数バックオフ、開発用 `LocalMockRemote` |
| `crates/vfs-win` | — (lib) | Windows Cloud Filter API (`cfapi`) VFS アダプタ（`Always-Full` プレースホルダー、バックグラウンドスキャナ遮断、ローカル編集監視、`SHAM_trash` 退避 & `PendingDelete` 投入） |
| `crates/vfs-linux` | — (lib) | Linux FUSE (`fuser`) VFS アダプタ（揮発 `InodeTable`、オンデマンド Hydrate、キャッシュ書き込み・`PendingDehydrate` 解放） |
| `crates/vfs-daemon` | `shamd` | 常駐デーモン（VFS マウント、Writeback / Delete / Connectivity+Reconcile ループ、IPC サーバー、`POST /trigger` HTTP エンドポイント、日次ログ、OS 通知、Windows 単一インスタンス Mutex & 終了フック） |
| `crates/vfsctl` | `shamctl` | IPC 制御 CLI および GitHub Releases セルフアップデータ |

### ビルドとテスト

Rust 2024 edition の stable ツールチェインが必要です。

```bash
# 全クレートのテスト実行
cargo test --workspace

# 現在のプラットフォーム向けリリースビルド
cargo build --release -p vfs-daemon -p vfsctl

# Linux 静的リンク (musl) ビルド（CI 同一構成・要 musl-tools）
CC_x86_64_unknown_linux_musl=musl-gcc \
CFLAGS_x86_64_unknown_linux_musl=-fcf-protection=none \
cargo build --release --target x86_64-unknown-linux-musl -p vfs-daemon -p vfsctl
```

Windows 環境でのリリースビルド：

```powershell
cargo build --release --target x86_64-pc-windows-msvc -p vfs-daemon -p vfsctl
```
