# Personal High-Performance VFS & SMB Sync Architecture v2.2

> AIコンテキスト用設計正本（Redundancy-First + Pinning & Thin IPC）

## 不変ルール
1. 正本はサーバー ZFS 生ディレクトリのみ。クライアントは揮発キャッシュ。
2. 同期ロジックの 8〜9 割を `sync-core` に集約し、OS アダプタは薄皮に徹する。
3. `sync-core` は BLAKE3 ハッシュ計算・Linux FUSE inode 永続化・`mount.cifs` を一切持たない。
4. 競合時は上書きせず `.conflict` へ退避。大量削除時はサーキットブレーカーで停止。
