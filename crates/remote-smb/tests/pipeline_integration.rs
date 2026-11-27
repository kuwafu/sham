use remote_smb::mock_local::LocalMockRemote;
use std::fs;
use std::path::Path;
use sync_core::db::repo::StateDb;
use sync_core::error::SyncError;
use sync_core::guard::ignore::IgnoreMatcher;
use sync_core::pipeline::hydrate::{hydrate_file, rehydrate_file};
use sync_core::pipeline::purge::gc_orphan_remote_tmps;
use sync_core::pipeline::reconcile::{reconcile, ReconcileOptions};
use sync_core::pipeline::writeback::{writeback_file, writeback_file_with_hook, WritebackOutcome};
use sync_core::state::lock::PathLockManager;
use sync_core::state::machine::FileState;
use sync_core::FetchContext;
use uuid::Uuid;

fn default_opts() -> ReconcileOptions {
    ReconcileOptions {
        sentinel_file: ".vfs_root_marker".into(),
        quiet_period_sec: 3,
        delete_breaker_min_count: 10,
        delete_breaker_ratio: 0.05,
        dry_run: false,
        approve_delete: false,
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[test]
fn sentinel_missing_aborts_reconcile() {
    let base = std::env::temp_dir().join(format!("sham_int_sent_{}", Uuid::new_v4()));
    let remote = LocalMockRemote::new(base.join("srv")).unwrap();
    let db = StateDb::open_in_memory().unwrap();
    let locks = PathLockManager::new();

    let err = reconcile(
        &remote,
        &db,
        &locks,
        &base.join("cache"),
        &IgnoreMatcher::default(),
        &default_opts(),
        now_unix() + 100,
    )
    .unwrap_err();
    assert!(matches!(err, SyncError::SentinelMissing));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn mass_delete_circuit_breaker_blocks_and_recovers_on_approve() {
    let base = std::env::temp_dir().join(format!("sham_int_brk_{}", Uuid::new_v4()));
    let srv = base.join("srv");
    let cache = base.join("cache");
    let remote = LocalMockRemote::new(&srv).unwrap();
    fs::write(srv.join(".vfs_root_marker"), b"ok").unwrap();

    for i in 0..20 {
        fs::write(srv.join(format!("doc_{i:02}.md")), format!("body {i}")).unwrap();
    }

    let db = StateDb::open_in_memory().unwrap();
    let locks = PathLockManager::new();
    let ignore = IgnoreMatcher::default();
    let future_now = now_unix() + 100;

    let r1 = reconcile(&remote, &db, &locks, &cache, &ignore, &default_opts(), future_now).unwrap();
    assert_eq!(r1.added.len(), 20);

    // サーバー側で3件削除 (20件中3件 = 15% >= 5% でブレーカー発動)
    for i in 0..3 {
        fs::remove_file(srv.join(format!("doc_{i:02}.md"))).unwrap();
    }

    let err = reconcile(&remote, &db, &locks, &cache, &ignore, &default_opts(), future_now).unwrap_err();
    assert!(matches!(err, SyncError::CircuitBreakerTripped { count: 3, .. }));
    assert_eq!(db.list_all().unwrap().len(), 20);

    // approve_delete = true で承認すると削除実行
    let mut approved = default_opts();
    approved.approve_delete = true;
    let r2 = reconcile(&remote, &db, &locks, &cache, &ignore, &approved, future_now).unwrap();
    assert_eq!(r2.deleted.len(), 3);
    assert_eq!(db.list_all().unwrap().len(), 17);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn hydrate_writeback_and_toctou_conflict_preservation() {
    let base = std::env::temp_dir().join(format!("sham_int_wb_{}", Uuid::new_v4()));
    let srv = base.join("srv");
    let cache = base.join("cache");
    let remote = LocalMockRemote::new(&srv).unwrap();
    fs::write(srv.join(".vfs_root_marker"), b"ok").unwrap();
    fs::create_dir_all(srv.join("lectures")).unwrap();
    fs::write(srv.join("lectures/note.md"), b"v1 from server").unwrap();

    let db = StateDb::open_in_memory().unwrap();
    let locks = PathLockManager::new();
    let future_now = now_unix() + 100;

    reconcile(&remote, &db, &locks, &cache, &IgnoreMatcher::default(), &default_opts(), future_now).unwrap();

    // 背景先読みは拒否されること
    assert!(hydrate_file(
        &remote,
        &db,
        &locks,
        &cache,
        "lectures/note.md",
        FetchContext::BackgroundPrefetch,
        1024,
        future_now,
        |_| Ok(100_000_000),
    )
    .is_err());

    // 明示的Hydrate
    let hyd = hydrate_file(
        &remote,
        &db,
        &locks,
        &cache,
        "lectures/note.md",
        FetchContext::UserExplicit,
        1024,
        future_now,
        |_| Ok(100_000_000),
    )
    .unwrap();
    assert_eq!(fs::read(&hyd.cache_path).unwrap(), b"v1 from server");

    // 通常書戻し (Clean -> Dirty -> Synced)
    fs::write(&hyd.cache_path, b"v2 edited on client").unwrap();
    db.set_state("lectures/note.md", FileState::Dirty).unwrap();
    let wb1 = writeback_file(&remote, &db, &locks, &cache, "lectures/note.md", "20261125").unwrap();
    assert!(matches!(wb1, WritebackOutcome::Synced { .. }));
    assert_eq!(fs::read(srv.join("lectures/note.md")).unwrap(), b"v2 edited on client");

    // TOCTOU検証: .tmp転送完了後・rename直前にサーバー側が直接上書きされたケース
    fs::write(&hyd.cache_path, b"v3 client edit that must not overwrite server").unwrap();
    db.set_state("lectures/note.md", FileState::Dirty).unwrap();
    let srv_file = srv.join("lectures/note.md");
    let wb2 = writeback_file_with_hook(
        &remote,
        &db,
        &locks,
        &cache,
        "lectures/note.md",
        "20261125_toctou",
        || {
            // 転送中にサーバー側自作スクリプトが直接ファイルを書き換えた状況を再現
            fs::write(&srv_file, b"v3_server_direct_write_longer_payload").unwrap();
        },
    )
    .unwrap();

    match wb2 {
        WritebackOutcome::Conflicted { conflict_path, .. } => {
            assert!(
                conflict_path.starts_with("lectures/note (conflict_20261125_toctou_")
                    && conflict_path.ends_with(").md"),
                "unexpected conflict path: {conflict_path}"
            );
            // サーバー正本は無傷
            assert_eq!(fs::read(&srv_file).unwrap(), b"v3_server_direct_write_longer_payload");
            // クライアント編集分も conflict として無条件保全
            assert_eq!(
                fs::read(srv.join(&conflict_path)).unwrap(),
                b"v3 client edit that must not overwrite server"
            );
        }
        other => panic!("expected Conflicted, got {other:?}"),
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn lru_protects_pinned_and_orphan_tmp_gc_cleans_old_tmps() {
    let base = std::env::temp_dir().join(format!("sham_int_pin_{}", Uuid::new_v4()));
    let srv = base.join("srv");
    let cache = base.join("cache");
    let remote = LocalMockRemote::new(&srv).unwrap();
    fs::write(srv.join(".vfs_root_marker"), b"ok").unwrap();
    fs::write(srv.join("pinned.bin"), vec![1u8; 500]).unwrap();
    fs::write(srv.join("evictable.bin"), vec![2u8; 500]).unwrap();
    fs::write(srv.join("new.bin"), vec![3u8; 400]).unwrap();
    fs::write(srv.join(".tmp_sync_orphan_old"), b"abandoned").unwrap();

    let db = StateDb::open_in_memory().unwrap();
    let locks = PathLockManager::new();
    let future_now = now_unix() + 7200; // 2時間後として扱う

    reconcile(&remote, &db, &locks, &cache, &IgnoreMatcher::default(), &default_opts(), future_now).unwrap();

    // pinned.bin と evictable.bin をHydrateし、pinned.bin だけ Pin 留め
    let h_pin = hydrate_file(&remote, &db, &locks, &cache, "pinned.bin", FetchContext::UserExplicit, 0, future_now - 200, |_| Ok(10_000)).unwrap();
    let h_ev = hydrate_file(&remote, &db, &locks, &cache, "evictable.bin", FetchContext::UserExplicit, 0, future_now - 100, |_| Ok(10_000)).unwrap();
    db.set_pin("pinned.bin", true).unwrap();
    locks.set_state_and_pin("pinned.bin", FileState::Clean, true);

    // 空き容量が足りない状況(free=600, min_free=500, file=400 -> required=900, shortfall=300)で new.bin をHydrate
    let _h_new = hydrate_file(
        &remote,
        &db,
        &locks,
        &cache,
        "new.bin",
        FetchContext::UserExplicit,
        500,
        future_now,
        |_| Ok(600),
    )
    .unwrap();

    // evictable.bin がパージされ、pinned.bin は無傷で残ること
    assert!(!h_ev.cache_path.exists());
    assert!(h_pin.cache_path.exists());
    assert_eq!(db.get("evictable.bin").unwrap().unwrap().state, FileState::Placeholder);
    assert_eq!(db.get("pinned.bin").unwrap().unwrap().state, FileState::Clean);

    // 1時間超の孤児 .tmp_sync_ がGCで消えること
    let deleted_tmps = gc_orphan_remote_tmps(&remote, future_now, 3600).unwrap();
    assert_eq!(deleted_tmps, vec![".tmp_sync_orphan_old"]);
    assert!(!Path::new(&srv.join(".tmp_sync_orphan_old")).exists());

    // Pin 留めファイルがリモート更新された場合、rehydrate_file で最新キャッシュへ差し替わること
    fs::write(srv.join("pinned.bin"), vec![9u8; 700]).unwrap();
    let rec_rep = reconcile(
        &remote,
        &db,
        &locks,
        &cache,
        &IgnoreMatcher::default(),
        &default_opts(),
        future_now + 100,
    )
    .unwrap();
    assert_eq!(rec_rep.pinned_needs_rehydrate, vec!["pinned.bin"]);
    let h_pin_new = rehydrate_file(
        &remote,
        &db,
        &locks,
        &cache,
        "pinned.bin",
        FetchContext::UserExplicit,
        0,
        future_now + 100,
        |_| Ok(10_000),
    )
    .unwrap();
    assert!(!h_pin_new.already_hydrated);
    assert_eq!(fs::read(&h_pin_new.cache_path).unwrap(), vec![9u8; 700]);
    assert!(!h_pin.cache_path.exists());

    let _ = fs::remove_dir_all(&base);
}
