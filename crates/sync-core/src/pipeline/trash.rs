use crate::error::Result;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use tracing::{debug, info, warn};

/// Unix epoch 秒を UTC の (year, month, day, hour, min, sec) に変換する
pub fn unix_to_utc_ymdhms(unix_sec: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = unix_sec.div_euclid(86_400);
    let rem = unix_sec.rem_euclid(86_400) as u32;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32, hour, min, sec)
}

pub fn format_utc_date(unix_sec: i64) -> String {
    let (y, m, d, _, _, _) = unix_to_utc_ymdhms(unix_sec);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn format_utc_stamp(unix_sec: i64) -> String {
    let (y, m, d, h, mi, s) = unix_to_utc_ymdhms(unix_sec);
    format!("{y:04}{m:02}{d:02}_{h:02}{mi:02}{s:02}")
}

fn append_deleted_stamp(rel_path: &Path, stamp: &str) -> PathBuf {
    let file_name = rel_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let stamped = match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}.deleted_{stamp}.{ext}"),
        _ => format!("{file_name}.deleted_{stamp}"),
    };
    match rel_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(stamped),
        _ => PathBuf::from(stamped),
    }
}

/// 二層退避: 相対パス構造を維持して SHAM_trash へ退避する。
/// - 同一ドライブならハードリンク (追加容量 0KB)、失敗時はコピーへフォールバック
/// - 同名衝突時は `<stem>.deleted_YYYYMMDD_HHMMSS.<ext>` 形式でリネーム
/// - 退避ファイルに読み取り専用属性を自動付与
pub fn archive_to_trash(
    trash_dir: &Path,
    norm_path: &str,
    src_file: &Path,
    now_sec: i64,
) -> Result<PathBuf> {
    if !src_file.is_file() {
        return Ok(trash_dir.join(norm_path));
    }

    let rel = PathBuf::from(norm_path);
    let mut dest = trash_dir.join(&rel);
    if dest.exists() {
        let stamp = format_utc_stamp(now_sec);
        let mut candidate = trash_dir.join(append_deleted_stamp(&rel, &stamp));
        let mut seq = 1u32;
        while candidate.exists() {
            let unique_stamp = format!("{stamp}_{seq}");
            candidate = trash_dir.join(append_deleted_stamp(&rel, &unique_stamp));
            seq += 1;
        }
        dest = candidate;
    }

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }

    if fs::hard_link(src_file, &dest).is_err() {
        fs::copy(src_file, &dest)?;
    }

    if let Ok(meta) = fs::metadata(&dest) {
        let mut perms = meta.permissions();
        perms.set_readonly(true);
        if let Err(e) = fs::set_permissions(&dest, perms) {
            debug!(path = %dest.display(), error = %e, "failed to set readonly on trashed file");
        }
    }

    info!(src = %norm_path, dest = %dest.display(), "archived file to SHAM_trash");
    Ok(dest)
}

/// 保持日数 (default: 30日) を経過した退避ファイルを削除し、空ディレクトリを整理する
pub fn gc_trash(trash_dir: &Path, retention_days: u64, now_sec: i64) -> Result<usize> {
    if !trash_dir.exists() || retention_days == 0 {
        return Ok(0);
    }
    let cutoff = now_sec.saturating_sub((retention_days as i64).saturating_mul(86_400));
    let mut removed = 0usize;
    gc_dir_recursive(trash_dir, trash_dir, cutoff, &mut removed);
    if removed > 0 {
        info!(removed, retention_days, "SHAM_trash retention GC completed");
    }
    Ok(removed)
}

fn gc_dir_recursive(root: &Path, dir: &Path, cutoff_sec: i64, removed: &mut usize) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            gc_dir_recursive(root, &path, cutoff_sec, removed);
            if path != root {
                let _ = fs::remove_dir(&path);
            }
            continue;
        }
        let mtime_sec = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(i64::MAX);
        if mtime_sec < cutoff_sec {
            let mut perms = meta.permissions();
            if perms.readonly() {
                perms.set_readonly(false);
                let _ = fs::set_permissions(&path, perms);
            }
            match fs::remove_file(&path) {
                Ok(()) => *removed += 1,
                Err(e) => warn!(path = %path.display(), error = %e, "failed to GC expired trash file"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn archive_handles_collision_readonly_and_gc() {
        let base = std::env::temp_dir().join(format!("sham_trash_test_{}", uuid::Uuid::new_v4()));
        let trash = base.join("SHAM_trash");
        let src = base.join("sample.txt");
        fs::create_dir_all(&base).unwrap();
        fs::write(&src, b"v1").unwrap();

        let p1 = archive_to_trash(&trash, "notes/sample.txt", &src, 1_795_680_000).unwrap();
        assert!(p1.exists());
        assert!(fs::metadata(&p1).unwrap().permissions().readonly());

        // 同名衝突時は .deleted_YYYYMMDD_HHMMSS 付きにリネーム退避
        let src2 = base.join("sample2.txt");
        fs::write(&src2, b"v2").unwrap();
        let p2 = archive_to_trash(&trash, "notes/sample.txt", &src2, 1_795_680_000).unwrap();
        assert_ne!(p1, p2);
        assert!(p2.file_name().unwrap().to_string_lossy().contains(".deleted_"));
        assert!(fs::metadata(&p2).unwrap().permissions().readonly());

        // 未来の時刻で GC すると両方消える
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs() as i64;
        let removed = gc_trash(&trash, 1, now + 200_000).unwrap();
        assert_eq!(removed, 2);
        let _ = fs::remove_dir_all(&base);
    }
}
