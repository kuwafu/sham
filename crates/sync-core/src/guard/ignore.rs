/// サーバー走査時のファイル種別（symlink / FIFO / device node 排除用）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    RegularFile,
    Directory,
    Symlink,
    Special,
}

impl EntryKind {
    pub fn is_syncable(self) -> bool {
        matches!(self, Self::RegularFile | Self::Directory)
    }
}

/// REM-02 誤配置防波堤: デフォルトで同期から除外する開発系ディレクトリ
const DEFAULT_IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    ".recycle",
];

#[derive(Debug, Clone)]
pub struct IgnoreMatcher {
    ignored_dirs: Vec<String>,
    ignored_exts: Vec<String>,
    exact_names: Vec<String>,
}

impl Default for IgnoreMatcher {
    fn default() -> Self {
        Self {
            ignored_dirs: DEFAULT_IGNORED_DIRS.iter().map(|s| s.to_string()).collect(),
            ignored_exts: Vec::new(),
            exact_names: Vec::new(),
        }
    }
}

impl IgnoreMatcher {
    /// `.syncignore` のテキスト内容を追加パースしてマッチャーを構築
    pub fn from_syncignore(content: &str) -> Self {
        let mut m = Self::default();
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(dir) = line.strip_suffix('/') {
                m.ignored_dirs.push(dir.to_string());
            } else if let Some(ext) = line.strip_prefix("*.") {
                m.ignored_exts.push(ext.to_ascii_lowercase());
            } else {
                m.exact_names.push(line.to_string());
            }
        }
        m
    }

    /// 正規化済み相対パスが除外対象か判定
    pub fn is_ignored(&self, norm_rel_path: &str) -> bool {
        let segments: Vec<&str> = norm_rel_path.split('/').collect();
        for seg in &segments {
            if self.ignored_dirs.iter().any(|d| d == seg) {
                return true;
            }
            if self.exact_names.iter().any(|n| n == seg) {
                return true;
            }
        }
        if let Some(last) = segments.last() {
            if let Some((_, ext)) = last.rsplit_once('.') {
                let ext_lower = ext.to_ascii_lowercase();
                if self.ignored_exts.iter().any(|e| e == &ext_lower) {
                    return true;
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_dev_artifacts_and_custom_rules() {
        let matcher = IgnoreMatcher::from_syncignore(
            "# comment\nbuild/\n*.o\nsecret.env\n",
        );
        assert!(matcher.is_ignored("proj/target/debug/sham"));
        assert!(matcher.is_ignored("web/node_modules/pkg/index.js"));
        assert!(matcher.is_ignored("repo/.git/HEAD"));
        assert!(matcher.is_ignored("cpp/build/app"));
        assert!(matcher.is_ignored("cpp/main.o"));
        assert!(matcher.is_ignored("ops/secret.env"));
        assert!(!matcher.is_ignored("lectures/2026_fall/bio.pdf"));
    }

    #[test]
    fn rejects_symlinks_and_special_files() {
        assert!(EntryKind::RegularFile.is_syncable());
        assert!(EntryKind::Directory.is_syncable());
        assert!(!EntryKind::Symlink.is_syncable());
        assert!(!EntryKind::Special.is_syncable());
    }
}
