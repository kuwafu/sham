use std::collections::{HashMap, HashSet};
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathRejectReason {
    Empty,
    Traversal,
    ControlChar,
    ForbiddenChar(char),
    TrailingDotOrSpace,
    ReservedDeviceName(String),
    TempOrSystemFile,
}

const FORBIDDEN_CHARS: &[char] = &['<', '>', ':', '"', '|', '?', '*'];

const RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL",
    "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
    "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 相対パスを NFC 正規化 + `/` 区切り統一して返す。パストラバーサルは拒否。
pub fn normalize_rel_path(raw: &str) -> Result<String, PathRejectReason> {
    let nfc: String = raw.nfc().collect();
    let unified = nfc.replace('\\', "/");
    let trimmed = unified.trim_matches('/');
    if trimmed.is_empty() {
        return Err(PathRejectReason::Empty);
    }

    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(PathRejectReason::Traversal);
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(PathRejectReason::Empty);
    }
    Ok(parts.join("/"))
}

/// 単一パスセグメントが Windows / SMB / 同期ルール上安全か検査する
pub fn validate_segment(seg: &str) -> Result<(), PathRejectReason> {
    if seg.is_empty() {
        return Err(PathRejectReason::Empty);
    }
    if seg == "." || seg == ".." {
        return Err(PathRejectReason::Traversal);
    }
    if is_temp_or_internal_name(seg) {
        return Err(PathRejectReason::TempOrSystemFile);
    }
    if seg.ends_with(' ') || seg.ends_with('.') {
        return Err(PathRejectReason::TrailingDotOrSpace);
    }
    for ch in seg.chars() {
        if (ch as u32) < 0x20 {
            return Err(PathRejectReason::ControlChar);
        }
        if FORBIDDEN_CHARS.contains(&ch) {
            return Err(PathRejectReason::ForbiddenChar(ch));
        }
    }

    // 拡張子を除いたベース名で Windows 予約デバイス名を検査 (例: "con.txt" もNG)
    let stem = seg.split('.').next().unwrap_or(seg).to_ascii_uppercase();
    if RESERVED_NAMES.contains(&stem.as_str()) {
        return Err(PathRejectReason::ReservedDeviceName(stem));
    }
    Ok(())
}

/// Office 7段階変態保存の一時ファイル・SHAM内部制御ファイルを除外判定
pub fn is_temp_or_internal_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.starts_with("~$")
        || name.starts_with(".tmp_sync_")
        || name == ".vfs_root_marker"
        || name == ".recycle"
        || lower.ends_with(".tmp")
        || lower.ends_with(".crdownload")
        || lower.ends_with(".part")
        || lower == "thumbs.db"
        || lower == "desktop.ini"
        || name == ".DS_Store"
}

/// 相対パス全体の正規化＋全セグメント検証
pub fn sanitize_and_validate(raw: &str) -> Result<String, PathRejectReason> {
    let norm = normalize_rel_path(raw)?;
    for seg in norm.split('/') {
        validate_segment(seg)?;
    }
    Ok(norm)
}

/// Linux サーバー上のケース違い重複 (例: "a.txt" と "A.txt") を一括検出して隔離対象を返す
pub fn detect_case_collisions<'a, I>(paths: I) -> HashSet<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut seen: HashMap<String, Vec<String>> = HashMap::new();
    for p in paths {
        let key = p.to_lowercase();
        seen.entry(key).or_default().push(p.to_string());
    }
    seen.into_values()
        .filter(|group| group.len() > 1)
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_nfc_and_separators() {
        // NFD の "が" (U+304B + U+3099) が NFC の "が" (U+304C) になること
        let nfd = "lectures\\か\u{3099}い論/note.md";
        let got = sanitize_and_validate(nfd).unwrap();
        assert_eq!(got, "lectures/がい論/note.md");
    }

    #[test]
    fn rejects_windows_hazards_and_office_temps() {
        assert_eq!(
            sanitize_and_validate("a/b:c.txt"),
            Err(PathRejectReason::ForbiddenChar(':'))
        );
        assert_eq!(
            sanitize_and_validate("docs/CON.txt"),
            Err(PathRejectReason::ReservedDeviceName("CON".into()))
        );
        assert_eq!(
            sanitize_and_validate("docs/report. "),
            Err(PathRejectReason::TrailingDotOrSpace)
        );
        assert_eq!(
            sanitize_and_validate("docs/~$report.docx"),
            Err(PathRejectReason::TempOrSystemFile)
        );
        assert_eq!(
            sanitize_and_validate("docs/.tmp_sync_12345"),
            Err(PathRejectReason::TempOrSystemFile)
        );
        assert_eq!(
            sanitize_and_validate("../etc/passwd"),
            Err(PathRejectReason::Traversal)
        );
    }

    #[test]
    fn detects_case_collisions() {
        let cols = detect_case_collisions(["dir/Note.md", "dir/note.md", "dir/other.md"]);
        assert!(cols.contains("dir/Note.md"));
        assert!(cols.contains("dir/note.md"));
        assert!(!cols.contains("dir/other.md"));
    }
}
