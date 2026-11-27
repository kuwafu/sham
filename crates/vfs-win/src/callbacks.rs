use crate::cfapi_sync::take_internal_delete;
use dashmap::DashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::mem::{offset_of, size_of};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use sync_core::db::repo::{PendingDeleteRecord, StateDb};
use sync_core::guard::filename::sanitize_and_validate;
use sync_core::guard::ignore::IgnoreMatcher;
use sync_core::pipeline::hydrate::{available_disk_bytes, hydrate_file};
use sync_core::pipeline::trash::archive_to_trash;
use sync_core::state::lock::PathLockManager;
use sync_core::{FetchContext, RemoteStorage};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    NTSTATUS, STATUS_CLOUD_FILE_IN_USE, STATUS_CLOUD_FILE_NETWORK_UNAVAILABLE,
    STATUS_CLOUD_FILE_REQUEST_ABORTED, STATUS_CLOUD_FILE_UNSUCCESSFUL, STATUS_SUCCESS,
};
use windows::Win32::Storage::CloudFilters::{
    CfExecute, CF_CALLBACK_CLOSE_COMPLETION_FLAG_DELETED,
    CF_CALLBACK_FETCH_DATA_FLAG_EXPLICIT_HYDRATION, CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS,
    CF_CALLBACK_RENAME_FLAG_TARGET_IN_SCOPE, CF_OPERATION_ACK_DELETE_FLAG_NONE,
    CF_OPERATION_ACK_RENAME_FLAG_NONE, CF_OPERATION_INFO, CF_OPERATION_PARAMETERS,
    CF_OPERATION_PARAMETERS_0, CF_OPERATION_PARAMETERS_0_0, CF_OPERATION_PARAMETERS_0_4,
    CF_OPERATION_PARAMETERS_0_6, CF_OPERATION_PARAMETERS_0_7,
    CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
    CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAG_DISABLE_ON_DEMAND_POPULATION, CF_OPERATION_TYPE,
    CF_OPERATION_TYPE_ACK_DELETE, CF_OPERATION_TYPE_ACK_RENAME, CF_OPERATION_TYPE_TRANSFER_DATA,
    CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS,
};

const TRANSFER_CHUNK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct CandidateEdit {
    pub size: u64,
    pub mtime_sec: i64,
    pub observed_at: Instant,
}

pub struct CallbackContext<R: RemoteStorage + 'static> {
    pub sync_root: PathBuf,
    pub remote: Arc<R>,
    pub db: Arc<StateDb>,
    pub locks: Arc<PathLockManager>,
    pub cache_dir: PathBuf,
    pub trash_dir: PathBuf,
    pub min_free_bytes: u64,
    pub writeback_tx: UnboundedSender<String>,
    pub delete_tx: UnboundedSender<String>,
    pub hydrated_tx: UnboundedSender<String>,
    pub active_fetches: Arc<DashMap<i64, Arc<AtomicBool>>>,
    pub candidate_edits: Arc<DashMap<String, CandidateEdit>>,
    pub ignore: IgnoreMatcher,
}

struct FetchGuard {
    map: Arc<DashMap<i64, Arc<AtomicBool>>>,
    req_key: i64,
}

impl Drop for FetchGuard {
    fn drop(&mut self) {
        self.map.remove(&self.req_key);
    }
}

fn now_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

unsafe fn pcwstr_to_string(p: PCWSTR) -> String {
    if p.0.is_null() {
        return String::new();
    }
    unsafe {
        let mut len = 0usize;
        while *p.0.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p.0, len))
    }
}

fn strip_sync_root_path(sync_root: &Path, raw_win_path: &str) -> Option<String> {
    if raw_win_path.is_empty() {
        return None;
    }
    let raw_norm = raw_win_path.replace('/', "\\");
    let root_norm = sync_root.to_string_lossy().replace('/', "\\");
    let root_tail = root_norm
        .split(':')
        .nth(1)
        .unwrap_or(root_norm.as_ref())
        .trim_end_matches('\\');

    let rel_slice = if !root_tail.is_empty() {
        let raw_lower = raw_norm.to_ascii_lowercase();
        let tail_lower = root_tail.to_ascii_lowercase();
        if let Some(pos) = raw_lower.find(&tail_lower) {
            let after = &raw_norm[pos + tail_lower.len()..];
            if after.is_empty() {
                return None;
            }
            if !after.starts_with('\\') {
                // e.g. \Users\admin\SHAM_trash は \Users\admin\SHAM の配下ではない
                return None;
            }
            &after[1..]
        } else if raw_norm.starts_with('\\') || raw_norm.contains(':') {
            // SyncRoot 外の絶対パス・ボリュームパス
            return None;
        } else {
            raw_norm.as_str()
        }
    } else {
        raw_norm.as_str()
    };

    let trimmed = rel_slice.trim_start_matches('\\').replace('\\', "/");
    if trimmed.is_empty() {
        return None;
    }
    sanitize_and_validate(&trimmed).ok()
}

/// NormalizedPath を優先解決 (リネーム後の最新パスを常に得るため)、取れない場合のみ FileIdentity にフォールバック
unsafe fn extract_norm_path<R: RemoteStorage + 'static>(
    ctx: &CallbackContext<R>,
    info: &CF_CALLBACK_INFO,
) -> Option<String> {
    let full = unsafe { pcwstr_to_string(info.NormalizedPath) };
    if let Some(norm) = strip_sync_root_path(&ctx.sync_root, &full) {
        return Some(norm);
    }
    if !info.FileIdentity.is_null() && info.FileIdentityLength > 0 {
        let bytes = unsafe {
            std::slice::from_raw_parts(
                info.FileIdentity as *const u8,
                info.FileIdentityLength as usize,
            )
        };
        if let Ok(s) = std::str::from_utf8(bytes) {
            if let Ok(norm) = sanitize_and_validate(s) {
                return Some(norm);
            }
        }
    }
    None
}

unsafe fn classify_fetch_context(
    info: &CF_CALLBACK_INFO,
    params: &CF_CALLBACK_PARAMETERS,
) -> FetchContext {
    let flags = unsafe { params.Anonymous.FetchData.Flags };
    if flags.contains(CF_CALLBACK_FETCH_DATA_FLAG_EXPLICIT_HYDRATION) {
        return FetchContext::UserExplicit;
    }

    if !info.ProcessInfo.is_null() {
        let (img, priority) = unsafe {
            let proc_info = &*info.ProcessInfo;
            (
                pcwstr_to_string(proc_info.ImagePath).to_ascii_lowercase(),
                info.PriorityHint,
            )
        };
        let blocked_bg = [
            "searchindexer.exe",
            "searchprotocolhost.exe",
            "searchfilterhost.exe",
            "msmpeng.exe",
            "runtimebroker.exe",
            "dllhost.exe",
        ];
        if blocked_bg.iter().any(|b| img.ends_with(b)) {
            debug!(image = %img, "blocked background scanner hydration");
            return FetchContext::BackgroundPrefetch;
        }
        if img.ends_with("explorer.exe") && priority <= 2 {
            debug!(image = %img, priority, "blocked Explorer implicit thumbnail hydration");
            return FetchContext::BackgroundPrefetch;
        }
    }
    FetchContext::UserExplicit
}

fn make_op_info(info: &CF_CALLBACK_INFO, op_type: CF_OPERATION_TYPE) -> CF_OPERATION_INFO {
    CF_OPERATION_INFO {
        StructSize: size_of::<CF_OPERATION_INFO>() as u32,
        Type: op_type,
        ConnectionKey: info.ConnectionKey,
        TransferKey: info.TransferKey,
        CorrelationVector: std::ptr::null(),
        SyncStatus: std::ptr::null(),
        RequestKey: info.RequestKey,
    }
}

unsafe fn send_transfer_chunk(
    info: &CF_CALLBACK_INFO,
    offset: i64,
    data: &[u8],
    status: NTSTATUS,
) -> windows::core::Result<()> {
    let op_info = make_op_info(info, CF_OPERATION_TYPE_TRANSFER_DATA);
    let mut op_params = CF_OPERATION_PARAMETERS {
        ParamSize: (offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
            + size_of::<CF_OPERATION_PARAMETERS_0_0>()) as u32,
        Anonymous: CF_OPERATION_PARAMETERS_0 {
            TransferData: CF_OPERATION_PARAMETERS_0_0 {
                Flags: CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
                CompletionStatus: status,
                Buffer: if data.is_empty() {
                    std::ptr::null()
                } else {
                    data.as_ptr() as *const c_void
                },
                Offset: offset,
                Length: data.len() as i64,
            },
        },
    };
    unsafe { CfExecute(&op_info, &mut op_params) }
}

/// Route B: ローカル削除 / スコープ外移動時の SHAM_trash 退避 → DB削除 → キャッシュ削除 → PendingDelete 投入
fn enqueue_route_b_delete<R: RemoteStorage + 'static>(ctx: &CallbackContext<R>, norm: &str) {
    let ts = now_sec();
    let Ok(Some(rec)) = ctx.db.get(norm) else {
        return;
    };

    let mut cache_to_remove: Option<PathBuf> = None;
    if let Some(ref uuid) = rec.cache_uuid {
        let cache_path = ctx.cache_dir.join(uuid);
        if cache_path.is_file() {
            if let Err(e) = archive_to_trash(&ctx.trash_dir, norm, &cache_path, ts) {
                warn!(
                    path = %norm,
                    error = %e,
                    "failed to archive locally deleted cache to SHAM_trash; aborting remote delete"
                );
                return;
            }
            cache_to_remove = Some(cache_path);
        }
    }

    if let Err(e) = ctx.db.delete_prefix(norm) {
        warn!(path = %norm, error = %e, "failed to delete DB entries for Route B delete");
        return;
    }
    ctx.locks.remove_prefix(norm);
    ctx.candidate_edits.remove(norm);
    if let Some(cache_path) = cache_to_remove {
        let _ = std::fs::remove_file(&cache_path);
    }

    let pd = PendingDeleteRecord {
        norm_path: norm.to_string(),
        is_dir: rec.is_dir,
        base_size: rec.remote_size,
        base_mtime: rec.remote_mtime,
        queued_at: ts,
    };
    if let Err(e) = ctx.db.enqueue_pending_delete(&pd) {
        warn!(path = %norm, error = %e, "failed to enqueue PendingDelete");
        return;
    }
    let _ = ctx.delete_tx.send(norm.to_string());
    info!(path = %norm, "enqueued local deletion to PendingDelete pipeline");
}

pub unsafe extern "system" fn cb_fetch_placeholders(
    callback_info: *const CF_CALLBACK_INFO,
    _callback_params: *const CF_CALLBACK_PARAMETERS,
) {
    unsafe {
        let info = &*callback_info;
        let path = pcwstr_to_string(info.NormalizedPath);
        debug!(
            path = %path,
            "received FETCH_PLACEHOLDERS callback; returning 0 placeholders with DISABLE_ON_DEMAND_POPULATION"
        );

        let op_info = make_op_info(info, CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS);
        let mut op_params = CF_OPERATION_PARAMETERS {
            ParamSize: (offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
                + size_of::<CF_OPERATION_PARAMETERS_0_4>()) as u32,
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                TransferPlaceholders: CF_OPERATION_PARAMETERS_0_4 {
                    Flags: CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAG_DISABLE_ON_DEMAND_POPULATION,
                    CompletionStatus: STATUS_SUCCESS,
                    PlaceholderTotalCount: 0,
                    PlaceholderArray: std::ptr::null_mut(),
                    PlaceholderCount: 0,
                    EntriesProcessed: 0,
                },
            },
        };
        if let Err(e) = CfExecute(&op_info, &mut op_params) {
            warn!(path = %path, error = %e, "CfExecute(TRANSFER_PLACEHOLDERS) failed");
        }
    }
}

pub unsafe extern "system" fn cb_fetch_data<R: RemoteStorage + 'static>(
    callback_info: *const CF_CALLBACK_INFO,
    callback_params: *const CF_CALLBACK_PARAMETERS,
) {
    unsafe {
        let info = &*callback_info;
        let params = &*callback_params;
        let ctx = &*(info.CallbackContext as *const CallbackContext<R>);

        let req_offset = params.Anonymous.FetchData.RequiredFileOffset;
        let req_len = params.Anonymous.FetchData.RequiredLength;

        if req_offset < 0 || req_len < 0 {
            warn!(req_offset, req_len, "rejected negative cfapi fetch range");
            let _ = send_transfer_chunk(info, req_offset.max(0), &[], STATUS_CLOUD_FILE_UNSUCCESSFUL);
            return;
        }
        let Some(req_end) = req_offset.checked_add(req_len) else {
            warn!(req_offset, req_len, "rejected overflowing cfapi fetch range");
            let _ = send_transfer_chunk(info, req_offset, &[], STATUS_CLOUD_FILE_UNSUCCESSFUL);
            return;
        };

        let Some(norm_path) = extract_norm_path(ctx, info) else {
            let _ = send_transfer_chunk(info, req_offset, &[], STATUS_CLOUD_FILE_UNSUCCESSFUL);
            return;
        };

        let fetch_ctx = classify_fetch_context(info, params);
        if fetch_ctx != FetchContext::UserExplicit {
            info!(path = %norm_path, ?fetch_ctx, "rejected implicit/background hydration");
            let _ = send_transfer_chunk(info, req_offset, &[], STATUS_CLOUD_FILE_REQUEST_ABORTED);
            return;
        }

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let req_key = info.RequestKey;
        ctx.active_fetches.insert(req_key, Arc::clone(&cancel_flag));
        let _guard = FetchGuard {
            map: Arc::clone(&ctx.active_fetches),
            req_key,
        };

        if cancel_flag.load(Ordering::Relaxed) {
            let _ = send_transfer_chunk(info, req_offset, &[], STATUS_CLOUD_FILE_REQUEST_ABORTED);
            return;
        }

        let hydrated = match hydrate_file(
            ctx.remote.as_ref(),
            ctx.db.as_ref(),
            ctx.locks.as_ref(),
            &ctx.cache_dir,
            &norm_path,
            FetchContext::UserExplicit,
            ctx.min_free_bytes,
            now_sec(),
            available_disk_bytes,
        ) {
            Ok(h) => h,
            Err(e) => {
                warn!(path = %norm_path, error = %e, "cfapi hydrate_file failed");
                let st = match e {
                    sync_core::error::SyncError::Offline(_) => STATUS_CLOUD_FILE_NETWORK_UNAVAILABLE,
                    _ => STATUS_CLOUD_FILE_UNSUCCESSFUL,
                };
                let _ = send_transfer_chunk(info, req_offset, &[], st);
                return;
            }
        };

        if !hydrated.already_hydrated {
            let _ = ctx.hydrated_tx.send(norm_path.clone());
        }

        let Ok(mut file) = File::open(&hydrated.cache_path) else {
            let _ = send_transfer_chunk(info, req_offset, &[], STATUS_CLOUD_FILE_UNSUCCESSFUL);
            return;
        };

        if file.seek(SeekFrom::Start(req_offset as u64)).is_err() {
            let _ = send_transfer_chunk(info, req_offset, &[], STATUS_CLOUD_FILE_UNSUCCESSFUL);
            return;
        }

        let actual_file_len = file
            .metadata()
            .map(|m| m.len())
            .unwrap_or(hydrated.size);
        let total_file_len = i64::try_from(actual_file_len).unwrap_or(i64::MAX);
        let target_end = req_end.min(total_file_len);
        let mut cur_offset = req_offset;
        let mut buf = vec![0u8; TRANSFER_CHUNK_BYTES];

        if target_end <= cur_offset {
            let _ = send_transfer_chunk(info, cur_offset, &[], STATUS_SUCCESS);
            return;
        }

        while cur_offset < target_end {
            if cancel_flag.load(Ordering::Relaxed) {
                info!(path = %norm_path, req_key, "hydration transfer aborted by CANCEL_FETCH_DATA");
                let _ = send_transfer_chunk(info, cur_offset, &[], STATUS_CLOUD_FILE_REQUEST_ABORTED);
                return;
            }
            let want = ((target_end - cur_offset) as usize).min(TRANSFER_CHUNK_BYTES);
            match file.read(&mut buf[..want]) {
                Ok(0) => {
                    warn!(path = %norm_path, cur_offset, target_end, "unexpected EOF in cache during cfapi transfer");
                    let _ = send_transfer_chunk(info, cur_offset, &[], STATUS_CLOUD_FILE_UNSUCCESSFUL);
                    return;
                }
                Ok(n) => {
                    if let Err(e) = send_transfer_chunk(info, cur_offset, &buf[..n], STATUS_SUCCESS) {
                        warn!(path = %norm_path, error = %e, "CfExecute(TRANSFER_DATA) failed");
                        return;
                    }
                    cur_offset += n as i64;
                }
                Err(e) => {
                    warn!(path = %norm_path, error = %e, "cache read failed during cfapi transfer");
                    let _ = send_transfer_chunk(info, cur_offset, &[], STATUS_CLOUD_FILE_UNSUCCESSFUL);
                    return;
                }
            }
        }
    }
}

pub unsafe extern "system" fn cb_cancel_fetch_data<R: RemoteStorage + 'static>(
    callback_info: *const CF_CALLBACK_INFO,
    _callback_params: *const CF_CALLBACK_PARAMETERS,
) {
    unsafe {
        let info = &*callback_info;
        let ctx = &*(info.CallbackContext as *const CallbackContext<R>);
        let req_key = info.RequestKey;
        if let Some(flag) = ctx.active_fetches.get(&req_key) {
            flag.store(true, Ordering::Relaxed);
            debug!(req_key, "flagged active FETCH_DATA transfer for cancellation");
        }
    }
}

pub unsafe extern "system" fn cb_notify_delete<R: RemoteStorage + 'static>(
    callback_info: *const CF_CALLBACK_INFO,
    _callback_params: *const CF_CALLBACK_PARAMETERS,
) {
    unsafe {
        let info = &*callback_info;
        let ctx = &*(info.CallbackContext as *const CallbackContext<R>);

        let status = match extract_norm_path(ctx, info) {
            Some(norm) => match ctx.locks.check_mutation_allowed(&norm) {
                Ok(()) => STATUS_SUCCESS,
                Err(e) => {
                    warn!(path = %norm, error = %e, "blocked cfapi delete due to lock/dirty guard");
                    STATUS_CLOUD_FILE_IN_USE
                }
            },
            None => STATUS_SUCCESS,
        };

        let op_info = make_op_info(info, CF_OPERATION_TYPE_ACK_DELETE);
        let mut op_params = CF_OPERATION_PARAMETERS {
            ParamSize: (offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
                + size_of::<CF_OPERATION_PARAMETERS_0_7>()) as u32,
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                AckDelete: CF_OPERATION_PARAMETERS_0_7 {
                    Flags: CF_OPERATION_ACK_DELETE_FLAG_NONE,
                    CompletionStatus: status,
                },
            },
        };
        let _ = CfExecute(&op_info, &mut op_params);
    }
}

pub unsafe extern "system" fn cb_notify_rename<R: RemoteStorage + 'static>(
    callback_info: *const CF_CALLBACK_INFO,
    callback_params: *const CF_CALLBACK_PARAMETERS,
) {
    unsafe {
        let info = &*callback_info;
        let params = &*callback_params;
        let ctx = &*(info.CallbackContext as *const CallbackContext<R>);

        let rename_params = params.Anonymous.Rename;
        let in_scope = rename_params
            .Flags
            .contains(CF_CALLBACK_RENAME_FLAG_TARGET_IN_SCOPE);
        let target_raw = pcwstr_to_string(rename_params.TargetPath);

        let status = match extract_norm_path(ctx, info) {
            Some(src_norm) => match ctx.locks.check_mutation_allowed(&src_norm) {
                Err(e) => {
                    warn!(path = %src_norm, error = %e, "blocked cfapi rename due to lock/dirty guard");
                    STATUS_CLOUD_FILE_IN_USE
                }
                Ok(()) => {
                    let tracked = ctx.db.get(&src_norm).ok().flatten().is_some();
                    if !tracked {
                        // 未追跡の一時ファイル (Office 保存の中間ファイル等) は素通ししウォッチャーへ委譲
                        STATUS_SUCCESS
                    } else if in_scope {
                        match strip_sync_root_path(&ctx.sync_root, &target_raw) {
                            None => {
                                warn!(src = %src_norm, target = %target_raw, "rejected rename to invalid filename");
                                STATUS_CLOUD_FILE_UNSUCCESSFUL
                            }
                            Some(dst_norm) if ctx.ignore.is_ignored(&dst_norm) => {
                                enqueue_route_b_delete(ctx, &src_norm);
                                STATUS_SUCCESS
                            }
                            Some(dst_norm) => {
                                if let Err(e) = ctx.locks.check_mutation_allowed(&dst_norm) {
                                    warn!(from = %src_norm, to = %dst_norm, error = %e, "blocked cfapi rename target due to lock/dirty guard");
                                    STATUS_CLOUD_FILE_IN_USE
                                } else {
                                    match ctx.remote.rename_atomic(Path::new(&src_norm), Path::new(&dst_norm)) {
                                        Ok(_) => {
                                            if let Err(e) = ctx.db.rename_prefix(&src_norm, &dst_norm) {
                                                warn!(from = %src_norm, to = %dst_norm, error = %e, "db rename_prefix failed after remote rename");
                                            }
                                            ctx.locks.rename_prefix(&src_norm, &dst_norm);
                                            ctx.candidate_edits.remove(&src_norm);
                                            info!(from = %src_norm, to = %dst_norm, "propagated in-scope rename to remote");
                                            STATUS_SUCCESS
                                        }
                                        Err(e) => {
                                            warn!(from = %src_norm, to = %dst_norm, error = %e, "remote rename failed");
                                            STATUS_CLOUD_FILE_UNSUCCESSFUL
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        // In-Scope -> Out-of-Scope 移動は Route B (退避 + PendingDelete) へ移行
                        enqueue_route_b_delete(ctx, &src_norm);
                        STATUS_SUCCESS
                    }
                }
            },
            None => STATUS_SUCCESS,
        };

        let op_info = make_op_info(info, CF_OPERATION_TYPE_ACK_RENAME);
        let mut op_params = CF_OPERATION_PARAMETERS {
            ParamSize: (offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
                + size_of::<CF_OPERATION_PARAMETERS_0_6>()) as u32,
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                AckRename: CF_OPERATION_PARAMETERS_0_6 {
                    Flags: CF_OPERATION_ACK_RENAME_FLAG_NONE,
                    CompletionStatus: status,
                },
            },
        };
        let _ = CfExecute(&op_info, &mut op_params);
    }
}

pub unsafe extern "system" fn cb_close_completion<R: RemoteStorage + 'static>(
    callback_info: *const CF_CALLBACK_INFO,
    callback_params: *const CF_CALLBACK_PARAMETERS,
) {
    unsafe {
        let info = &*callback_info;
        let params = &*callback_params;
        let ctx = &*(info.CallbackContext as *const CallbackContext<R>);

        let Some(norm) = extract_norm_path(ctx, info) else {
            return;
        };

        if params
            .Anonymous
            .CloseCompletion
            .Flags
            .contains(CF_CALLBACK_CLOSE_COMPLETION_FLAG_DELETED)
        {
            if take_internal_delete(&norm) {
                debug!(path = %norm, "ignored daemon-initiated delete completion");
                return;
            }
            enqueue_route_b_delete(ctx, &norm);
            return;
        }

        // 編集クローズは直接ステージングせず、統合ウォッチャーの候補テーブルへ通知するのみ
        let full = ctx.sync_root.join(norm.replace('/', "\\"));
        let Ok(meta) = std::fs::metadata(&full) else {
            return;
        };
        if meta.is_dir() {
            return;
        }

        let size = meta.len();
        let mtime_sec = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        ctx.candidate_edits.insert(
            norm,
            CandidateEdit {
                size,
                mtime_sec,
                observed_at: Instant::now(),
            },
        );
    }
}
