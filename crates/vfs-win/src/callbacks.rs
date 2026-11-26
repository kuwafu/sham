use crate::cfapi_sync::stage_local_file_dirty;
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::mem::{offset_of, size_of};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use sync_core::db::repo::StateDb;
use sync_core::guard::filename::sanitize_and_validate;
use sync_core::pipeline::hydrate::{available_disk_bytes, hydrate_file};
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
    CF_OPERATION_ACK_DELETE_FLAG_NONE, CF_OPERATION_ACK_RENAME_FLAG_NONE, CF_OPERATION_INFO,
    CF_OPERATION_PARAMETERS, CF_OPERATION_PARAMETERS_0, CF_OPERATION_PARAMETERS_0_0,
    CF_OPERATION_PARAMETERS_0_6, CF_OPERATION_PARAMETERS_0_7, CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
    CF_OPERATION_TYPE, CF_OPERATION_TYPE_ACK_DELETE, CF_OPERATION_TYPE_ACK_RENAME,
    CF_OPERATION_TYPE_TRANSFER_DATA,
};

/// 4KB アライン保証チャンク (cldflt.sys 要件)
const TRANSFER_CHUNK_BYTES: usize = 256 * 1024;

pub struct CallbackContext<R: RemoteStorage + 'static> {
    pub sync_root: PathBuf,
    pub remote: Arc<R>,
    pub db: Arc<StateDb>,
    pub locks: Arc<PathLockManager>,
    pub cache_dir: PathBuf,
    pub min_free_bytes: u64,
    pub writeback_tx: UnboundedSender<String>,
    pub hydrated_tx: UnboundedSender<String>,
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

unsafe fn extract_norm_path<R: RemoteStorage + 'static>(
    ctx: &CallbackContext<R>,
    info: &CF_CALLBACK_INFO,
) -> Option<String> {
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
    let full = unsafe { pcwstr_to_string(info.NormalizedPath) };
    let root_str = ctx.sync_root.to_string_lossy();
    let trimmed = full
        .strip_prefix(root_str.as_ref())
        .or_else(|| {
            let tail = root_str.split(':').nth(1).unwrap_or("");
            full.strip_prefix(tail)
        })
        .unwrap_or(&full)
        .trim_start_matches('\\')
        .replace('\\', "/");
    sanitize_and_validate(&trimmed).ok()
}

/// Hydration Storm 防御②: 呼出元プロセス名・フラグから背景スキャン/サムネイル先読みを判定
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

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let hydrated = match hydrate_file(
            ctx.remote.as_ref(),
            ctx.db.as_ref(),
            ctx.locks.as_ref(),
            &ctx.cache_dir,
            &norm_path,
            FetchContext::UserExplicit,
            ctx.min_free_bytes,
            now,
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

        let total_file_len = hydrated.size as i64;
        let target_end = (req_offset + req_len).min(total_file_len);
        let mut cur_offset = req_offset;
        let mut buf = vec![0u8; TRANSFER_CHUNK_BYTES];

        if target_end <= cur_offset {
            let _ = send_transfer_chunk(info, cur_offset, &[], STATUS_SUCCESS);
            return;
        }

        while cur_offset < target_end {
            let want = ((target_end - cur_offset) as usize).min(TRANSFER_CHUNK_BYTES);
            match file.read(&mut buf[..want]) {
                Ok(0) => break,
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
    _callback_info: *const CF_CALLBACK_INFO,
    _callback_params: *const CF_CALLBACK_PARAMETERS,
) {
    debug!("cfapi cancel fetch data received");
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
    _callback_params: *const CF_CALLBACK_PARAMETERS,
) {
    unsafe {
        let info = &*callback_info;
        let ctx = &*(info.CallbackContext as *const CallbackContext<R>);

        let status = match extract_norm_path(ctx, info) {
            Some(norm) => match ctx.locks.check_mutation_allowed(&norm) {
                Ok(()) => STATUS_SUCCESS,
                Err(e) => {
                    warn!(path = %norm, error = %e, "blocked cfapi rename due to lock/dirty guard");
                    STATUS_CLOUD_FILE_IN_USE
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

        if params
            .Anonymous
            .CloseCompletion
            .Flags
            .contains(CF_CALLBACK_CLOSE_COMPLETION_FLAG_DELETED)
        {
            return;
        }

        let Some(norm) = extract_norm_path(ctx, info) else {
            return;
        };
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

        if let Ok(Some(rec)) = ctx.db.get(&norm) {
            if rec.remote_size != size || rec.remote_mtime != mtime_sec {
                let _ = stage_local_file_dirty(
                    &full,
                    &norm,
                    size,
                    mtime_sec,
                    &ctx.cache_dir,
                    &ctx.db,
                    &ctx.locks,
                    &ctx.writeback_tx,
                );
            }
        }
    }
}
