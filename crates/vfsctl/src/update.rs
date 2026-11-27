use flate2::read::GzDecoder;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tar::Archive;
use zip::ZipArchive;

pub const DEFAULT_RELEASE_API_URL: &str =
    "https://api.github.com/repos/kuwafu/sham/releases/latest";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct UpdateOptions {
    pub socket_path: PathBuf,
    pub check_only: bool,
    pub force: bool,
    pub json_output: bool,
}

#[derive(Debug, Deserialize)]
struct ReleaseResponse {
    tag_name: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let no_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let no_build = no_v.split('+').next().unwrap_or(no_v);
        let (core, pre) = match no_build.split_once('-') {
            Some((c, p)) => (c, Some(p.to_string())),
            None => (no_build, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() < 2 || parts.len() > 3 {
            return Err(format!("invalid version format: {raw}"));
        }
        let major = parts[0]
            .parse::<u64>()
            .map_err(|_| format!("invalid major version in: {raw}"))?;
        let minor = parts[1]
            .parse::<u64>()
            .map_err(|_| format!("invalid minor version in: {raw}"))?;
        let patch = if parts.len() == 3 {
            parts[2]
                .parse::<u64>()
                .map_err(|_| format!("invalid patch version in: {raw}"))?
        } else {
            0
        };
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)) {
            Ordering::Equal => match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => compare_prerelease(a, b),
            },
            ord => ord,
        }
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut ai = a.split('.');
    let mut bi = b.split('.');
    loop {
        match (ai.next(), bi.next()) {
            (Some(x), Some(y)) => {
                let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(nx), Ok(ny)) => nx.cmp(&ny),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        }
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(prefix: &str) -> io::Result<Self> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{ts}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 起動時に同ディレクトリの古い .old バイナリを自動削除する
pub fn cleanup_old_binaries() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cleanup_old_binaries_in(dir);
        }
    }
}

pub fn cleanup_old_binaries_in(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".old") && (lower.starts_with("shamd") || lower.starts_with("shamctl")) {
            let _ = fs::remove_file(&path);
        }
    }
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_global(Some(Duration::from_secs(300)))
        .build()
        .into()
}

fn user_agent() -> String {
    format!("shamctl/{CURRENT_VERSION}")
}

fn fetch_latest_release(agent: &ureq::Agent, api_url: &str) -> Result<ReleaseResponse, String> {
    let mut resp = agent
        .get(api_url)
        .header("User-Agent", &user_agent())
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("最新リリース情報の取得に失敗しました ({api_url}): {e}"))?;
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("リリース応答の読み込みに失敗しました: {e}"))?;
    serde_json::from_str::<ReleaseResponse>(&body)
        .map_err(|e| format!("リリース JSON のパースに失敗しました: {e}"))
}

fn download_file(agent: &ureq::Agent, url: &str, dest: &Path) -> Result<(), String> {
    let mut resp = agent
        .get(url)
        .header("User-Agent", &user_agent())
        .call()
        .map_err(|e| format!("ダウンロードに失敗しました ({url}): {e}"))?;
    let mut reader = resp.body_mut().as_reader();
    let mut out = File::create(dest)
        .map_err(|e| format!("保存ファイルの作成に失敗しました ({}): {e}", dest.display()))?;
    io::copy(&mut reader, &mut out)
        .map_err(|e| format!("ダウンロードデータの書き込みに失敗しました ({}): {e}", dest.display()))?;
    out.flush()
        .map_err(|e| format!("ファイルフラッシュに失敗しました ({}): {e}", dest.display()))?;
    Ok(())
}

fn normalize_tag(tag_name: &str) -> String {
    let trimmed = tag_name.trim();
    if trimmed.starts_with('v') {
        trimmed.to_string()
    } else if let Some(rest) = trimmed.strip_prefix('V') {
        format!("v{rest}")
    } else {
        format!("v{trimmed}")
    }
}

fn archive_name_for_current_os(tag_with_v: &str) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        Ok(format!("sham-{tag_with_v}-windows-x86_64.zip"))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(format!("sham-{tag_with_v}-linux-x86_64.tar.gz"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = tag_with_v;
        Err("この OS はセルフアップデートに対応していません".to_string())
    }
}

pub fn parse_sha256sums(content: &str, target_filename: &str) -> Result<String, String> {
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(raw_name) = parts.next() else {
            continue;
        };
        let clean_name = raw_name
            .trim_start_matches('*')
            .trim_start_matches("./");
        if clean_name == target_filename {
            if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(format!("SHA256SUMS.txt のハッシュ形式が不正です: {hash}"));
            }
            return Ok(hash.to_ascii_lowercase());
        }
    }
    Err(format!(
        "SHA256SUMS.txt 内に {target_filename} のエントリが見つかりません"
    ))
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(hex)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn extract_zip_binaries(
    archive_path: &Path,
    dest_dir: &Path,
    required_names: &[&str],
) -> Result<(), String> {
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("展開先ディレクトリの作成に失敗しました: {e}"))?;
    let file = File::open(archive_path)
        .map_err(|e| format!("ZIP アーカイブを開けません: {e}"))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| format!("ZIP アーカイブの読み込みに失敗しました: {e}"))?;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("ZIP エントリの読み込みに失敗しました: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let Some(fname) = Path::new(entry.name()).file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(&matched) = required_names
            .iter()
            .find(|&&req| req.eq_ignore_ascii_case(fname))
        {
            let out_path = dest_dir.join(matched);
            let mut out = File::create(&out_path)
                .map_err(|e| format!("展開ファイルを作成できません ({matched}): {e}"))?;
            io::copy(&mut entry, &mut out)
                .map_err(|e| format!("ZIP 展開に失敗しました ({matched}): {e}"))?;
            out.flush()
                .map_err(|e| format!("展開ファイルのフラッシュに失敗しました ({matched}): {e}"))?;
        }
    }

    for &req in required_names {
        let p = dest_dir.join(req);
        let meta = fs::metadata(&p)
            .map_err(|_| format!("アーカイブ内に必要なバイナリ {req} が見つかりません"))?;
        if meta.len() == 0 {
            return Err(format!("展開されたバイナリ {req} が空です"));
        }
    }
    Ok(())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn extract_targz_binaries(
    archive_path: &Path,
    dest_dir: &Path,
    required_names: &[&str],
) -> Result<(), String> {
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("展開先ディレクトリの作成に失敗しました: {e}"))?;
    let file = File::open(archive_path)
        .map_err(|e| format!("tar.gz アーカイブを開けません: {e}"))?;
    let gz = GzDecoder::new(file);
    let mut archive = Archive::new(gz);

    let entries = archive
        .entries()
        .map_err(|e| format!("tar.gz エントリの読み込みに失敗しました: {e}"))?;

    for entry_res in entries {
        let mut entry = entry_res
            .map_err(|e| format!("tar.gz エントリの展開に失敗しました: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| format!("tar.gz パス解析に失敗しました: {e}"))?;
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(&matched) = required_names.iter().find(|&&req| req == fname) {
            let out_path = dest_dir.join(matched);
            let mut out = File::create(&out_path)
                .map_err(|e| format!("展開ファイルを作成できません ({matched}): {e}"))?;
            io::copy(&mut entry, &mut out)
                .map_err(|e| format!("tar.gz 展開に失敗しました ({matched}): {e}"))?;
            out.flush()
                .map_err(|e| format!("展開ファイルのフラッシュに失敗しました ({matched}): {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(0o755));
            }
        }
    }

    for &req in required_names {
        let p = dest_dir.join(req);
        let meta = fs::metadata(&p)
            .map_err(|_| format!("アーカイブ内に必要なバイナリ {req} が見つかりません"))?;
        if meta.len() == 0 {
            return Err(format!("展開されたバイナリ {req} が空です"));
        }
    }
    Ok(())
}

fn try_send_shutdown(socket_path: &Path) -> bool {
    let Ok(mut stream) = crate::connect_ipc(socket_path) else {
        return false;
    };
    let req = "{\"cmd\":\"shutdown\"}\n";
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let _ = stream.flush();
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    let _ = reader.read_line(&mut resp);
    true
}

fn shutdown_running_daemon(primary_socket: &Path, quiet: bool) -> bool {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut candidates = vec![primary_socket.to_path_buf()];
    #[cfg(unix)]
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        let alt = PathBuf::from(xdg).join("sham.sock");
        if alt != primary_socket {
            candidates.push(alt);
        }
    }

    let mut active_socket = None;
    for sock in &candidates {
        if try_send_shutdown(sock) {
            active_socket = Some(sock.clone());
            break;
        }
    }

    let Some(sock) = active_socket else {
        if !quiet {
            println!("稼働中の shamd は検出されませんでした（停止ステップをスキップします）。");
        }
        return false;
    };

    if !quiet {
        println!(
            "shamd へ IPC 経由で shutdown を送信しました ({}). 停止を待機しています...",
            sock.display()
        );
    }

    // IPC サーバーが閉じるまで最大 10 秒待機
    for _ in 0..50 {
        thread::sleep(Duration::from_millis(200));
        if crate::connect_ipc(&sock).is_err() {
            break;
        }
    }
    // SQLite WAL チェックポイント完了の猶予
    thread::sleep(Duration::from_millis(500));
    true
}

#[cfg_attr(not(windows), allow(dead_code))]
fn replace_binaries_windows_style(
    extract_dir: &Path,
    target_dir: &Path,
    binary_names: &[&str],
) -> Result<(), String> {
    for &bin in binary_names {
        let src = extract_dir.join(bin);
        let dst = target_dir.join(bin);
        let old = target_dir.join(format!("{bin}.old"));

        if old.exists() {
            let _ = fs::remove_file(&old);
        }

        let mut renamed_to_old = false;
        if dst.exists() {
            let mut last_err = None;
            for _ in 0..25 {
                match fs::rename(&dst, &old) {
                    Ok(()) => {
                        renamed_to_old = true;
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        thread::sleep(Duration::from_millis(200));
                    }
                }
            }
            if let Some(e) = last_err {
                return Err(format!(
                    "{} を {} へ退避できませんでした: {e}",
                    dst.display(),
                    old.display()
                ));
            }
        }

        if let Err(e) = fs::copy(&src, &dst) {
            if renamed_to_old {
                let _ = fs::rename(&old, &dst);
            }
            return Err(format!(
                "新バイナリ {} の配置に失敗しました: {e}",
                dst.display()
            ));
        }
    }
    Ok(())
}

#[cfg_attr(windows, allow(dead_code))]
fn replace_binaries_unix_style(
    extract_dir: &Path,
    target_dir: &Path,
    binary_names: &[&str],
) -> Result<(), String> {
    let pid = std::process::id();
    for &bin in binary_names {
        let src = extract_dir.join(bin);
        let dst = target_dir.join(bin);
        let staging = target_dir.join(format!(".{bin}.new.{pid}"));

        fs::copy(&src, &staging).map_err(|e| {
            format!(
                "新バイナリの一時配置に失敗しました ({}): {e}",
                staging.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&staging, fs::Permissions::from_mode(0o755));
        }
        if let Err(e) = fs::rename(&staging, &dst) {
            let _ = fs::remove_file(&staging);
            return Err(format!(
                "新バイナリ {} の上書き配置に失敗しました: {e}",
                dst.display()
            ));
        }
    }
    Ok(())
}

fn replace_binaries(extract_dir: &Path, target_dir: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        replace_binaries_windows_style(extract_dir, target_dir, &["shamd.exe", "shamctl.exe"])
    }
    #[cfg(not(windows))]
    {
        replace_binaries_unix_style(extract_dir, target_dir, &["shamd", "shamctl"])
    }
}

fn restart_daemon_service() -> Result<(), String> {
    #[cfg(windows)]
    {
        let output = Command::new("schtasks")
            .args(["/run", "/tn", "SHAM-Daemon"])
            .output()
            .map_err(|e| format!("schtasks の実行に失敗しました: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(format!(
                "schtasks /run /tn \"SHAM-Daemon\" が失敗しました (exit={}): {} {}",
                output.status,
                stdout.trim(),
                stderr.trim()
            ));
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let output = Command::new("systemctl")
            .args(["--user", "restart", "shamd"])
            .output()
            .map_err(|e| format!("systemctl の実行に失敗しました: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(format!(
                "systemctl --user restart shamd が失敗しました (exit={}): {} {}",
                output.status,
                stdout.trim(),
                stderr.trim()
            ));
        }
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err("この OS ではサービス自動再起動に対応していません".to_string())
    }
}

pub fn run_update(opts: &UpdateOptions) -> Result<(), String> {
    let api_url = std::env::var("SHAM_UPDATE_API_URL")
        .unwrap_or_else(|_| DEFAULT_RELEASE_API_URL.to_string());
    let agent = http_agent();

    if !opts.json_output {
        println!("最新リリースを確認しています... (現在: v{CURRENT_VERSION})");
    }

    let release = fetch_latest_release(&agent, &api_url)?;
    let current_ver = SemVer::parse(CURRENT_VERSION)?;
    let latest_ver = SemVer::parse(&release.tag_name)?;
    let latest_tag = normalize_tag(&release.tag_name);

    if latest_ver <= current_ver && !opts.force {
        if opts.json_output {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "data": {
                        "updated": false,
                        "up_to_date": true,
                        "current": CURRENT_VERSION,
                        "latest": latest_tag,
                    }
                })
            );
        } else {
            println!("既に最新バージョンです (現在: v{CURRENT_VERSION}, 最新: {latest_tag})。");
        }
        return Ok(());
    }

    if opts.check_only {
        if opts.json_output {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "data": {
                        "updated": false,
                        "update_available": true,
                        "current": CURRENT_VERSION,
                        "latest": latest_tag,
                    }
                })
            );
        } else {
            println!(
                "新しいバージョンが利用可能です: v{CURRENT_VERSION} -> {latest_tag} (shamctl update で更新できます)"
            );
        }
        return Ok(());
    }

    let archive_name = archive_name_for_current_os(&latest_tag)?;
    let archive_asset = release
        .assets
        .iter()
        .find(|a| a.name == archive_name)
        .ok_or_else(|| {
            format!("リリース {latest_tag} にアセット {archive_name} が見つかりません")
        })?;
    let sums_asset = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS.txt")
        .ok_or_else(|| format!("リリース {latest_tag} に SHA256SUMS.txt が見つかりません"))?;

    let tmp = TempDirGuard::create("sham-update")
        .map_err(|e| format!("一時ディレクトリの作成に失敗しました: {e}"))?;
    let sums_path = tmp.path().join("SHA256SUMS.txt");
    let archive_path = tmp.path().join(&archive_name);
    let extract_dir = tmp.path().join("extracted");

    if !opts.json_output {
        println!("ダウンロード中: SHA256SUMS.txt");
    }
    download_file(&agent, &sums_asset.browser_download_url, &sums_path)?;

    if !opts.json_output {
        println!("ダウンロード中: {archive_name}");
    }
    download_file(&agent, &archive_asset.browser_download_url, &archive_path)?;

    let sums_content = fs::read_to_string(&sums_path)
        .map_err(|e| format!("SHA256SUMS.txt の読み込みに失敗しました: {e}"))?;
    let expected_hash = parse_sha256sums(&sums_content, &archive_name)?;
    let actual_hash = sha256_file(&archive_path)
        .map_err(|e| format!("SHA256 ハッシュ計算に失敗しました: {e}"))?;

    if actual_hash != expected_hash {
        return Err(format!(
            "SHA256 ハッシュ検証に失敗しました ({archive_name}): expected={expected_hash}, actual={actual_hash}"
        ));
    }
    if !opts.json_output {
        println!("SHA256 検証 OK ({actual_hash})");
    }

    #[cfg(target_os = "windows")]
    extract_zip_binaries(&archive_path, &extract_dir, &["shamd.exe", "shamctl.exe"])?;
    #[cfg(target_os = "linux")]
    extract_targz_binaries(&archive_path, &extract_dir, &["shamd", "shamctl"])?;

    let current_exe = std::env::current_exe()
        .map_err(|e| format!("実行ファイルパスの取得に失敗しました: {e}"))?;
    let target_dir = current_exe
        .parent()
        .ok_or_else(|| "インストール先ディレクトリを特定できませんでした".to_string())?;

    let was_running = shutdown_running_daemon(&opts.socket_path, opts.json_output);

    if !opts.json_output {
        println!("新バイナリを配置しています ({})...", target_dir.display());
    }
    replace_binaries(&extract_dir, target_dir)?;

    let restart_res = restart_daemon_service();
    let (restarted, restart_warning) = match restart_res {
        Ok(()) => {
            if !opts.json_output {
                println!("常駐プロセス (shamd) を再起動しました。");
            }
            (true, None)
        }
        Err(warn_msg) => {
            if !opts.json_output {
                eprintln!("警告: {warn_msg}");
            }
            (false, Some(warn_msg))
        }
    };

    if opts.json_output {
        println!(
            "{}",
            json!({
                "ok": true,
                "data": {
                    "updated": true,
                    "from": CURRENT_VERSION,
                    "to": latest_tag,
                    "sha256": actual_hash,
                    "install_dir": target_dir.display().to_string(),
                    "daemon_stopped": was_running,
                    "daemon_restarted": restarted,
                    "restart_warning": restart_warning,
                }
            })
        );
    } else {
        println!("SHAM のアップデートが完了しました: v{CURRENT_VERSION} -> {latest_tag}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn semver_parsing_and_ordering() {
        let v100 = SemVer::parse("1.0.0").unwrap();
        let v100_v = SemVer::parse("v1.0.0").unwrap();
        let v101 = SemVer::parse("v1.0.1").unwrap();
        let v120 = SemVer::parse("v1.2.0").unwrap();
        let v1100 = SemVer::parse("v1.10.0").unwrap();
        let v100_rc1 = SemVer::parse("v1.0.0-rc.1").unwrap();
        let v100_rc2 = SemVer::parse("v1.0.0-rc.2").unwrap();

        assert_eq!(v100, v100_v);
        assert!(v100 < v101);
        assert!(v120 < v1100);
        assert!(v100_rc1 < v100_rc2);
        assert!(v100_rc2 < v100);
    }

    #[test]
    fn parse_sha256sums_formats() {
        let sample = "\
ef432d9046013e94a238755eb67e503b6f60dd58a4bda6321118a8960073865d  sham-v1.0.0-linux-x86_64.tar.gz
96624e23b808a0c1e0e3708add0a50f36b47ee47d06bbfdfde71ad116821c27e *./sham-v1.0.0-windows-x86_64.zip
";
        assert_eq!(
            parse_sha256sums(sample, "sham-v1.0.0-linux-x86_64.tar.gz").unwrap(),
            "ef432d9046013e94a238755eb67e503b6f60dd58a4bda6321118a8960073865d"
        );
        assert_eq!(
            parse_sha256sums(sample, "sham-v1.0.0-windows-x86_64.zip").unwrap(),
            "96624e23b808a0c1e0e3708add0a50f36b47ee47d06bbfdfde71ad116821c27e"
        );
        assert!(parse_sha256sums(sample, "missing.zip").is_err());
    }

    #[test]
    fn sha256_and_archive_extraction_and_replacement_and_cleanup() {
        let tmp = TempDirGuard::create("sham-update-test").unwrap();

        // 1. ZIP extraction test
        let zip_path = tmp.path().join("test.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            zw.start_file("shamd.exe", opts).unwrap();
            zw.write_all(b"NEW_SHAMD_WIN").unwrap();
            zw.start_file("shamctl.exe", opts).unwrap();
            zw.write_all(b"NEW_SHAMCTL_WIN").unwrap();
            zw.finish().unwrap();
        }
        let hash = sha256_file(&zip_path).unwrap();
        assert_eq!(hash.len(), 64);

        let zip_out = tmp.path().join("zip_out");
        extract_zip_binaries(&zip_path, &zip_out, &["shamd.exe", "shamctl.exe"]).unwrap();
        assert_eq!(fs::read(zip_out.join("shamd.exe")).unwrap(), b"NEW_SHAMD_WIN");
        assert_eq!(fs::read(zip_out.join("shamctl.exe")).unwrap(), b"NEW_SHAMCTL_WIN");

        // Windows-style rename-to-.old replacement + cleanup test
        let win_install = tmp.path().join("win_install");
        fs::create_dir_all(&win_install).unwrap();
        fs::write(win_install.join("shamd.exe"), b"OLD_SHAMD").unwrap();
        fs::write(win_install.join("shamctl.exe"), b"OLD_SHAMCTL").unwrap();
        fs::write(win_install.join("keep.old"), b"UNRELATED").unwrap();

        replace_binaries_windows_style(&zip_out, &win_install, &["shamd.exe", "shamctl.exe"])
            .unwrap();
        assert_eq!(fs::read(win_install.join("shamd.exe")).unwrap(), b"NEW_SHAMD_WIN");
        assert_eq!(fs::read(win_install.join("shamd.exe.old")).unwrap(), b"OLD_SHAMD");
        assert_eq!(fs::read(win_install.join("shamctl.exe")).unwrap(), b"NEW_SHAMCTL_WIN");
        assert_eq!(fs::read(win_install.join("shamctl.exe.old")).unwrap(), b"OLD_SHAMCTL");

        cleanup_old_binaries_in(&win_install);
        assert!(!win_install.join("shamd.exe.old").exists());
        assert!(!win_install.join("shamctl.exe.old").exists());
        assert!(win_install.join("shamd.exe").exists());
        assert!(win_install.join("keep.old").exists());

        // 2. tar.gz extraction + Unix-style atomic replacement test
        let tgz_path = tmp.path().join("test.tar.gz");
        {
            let f = File::create(&tgz_path).unwrap();
            let gz = GzEncoder::new(f, Compression::default());
            let mut builder = tar::Builder::new(gz);
            for (name, data) in [("shamd", &b"NEW_SHAMD_LINUX"[..]), ("shamctl", &b"NEW_SHAMCTL_LINUX"[..])] {
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(data.len() as u64);
                hdr.set_mode(0o755);
                hdr.set_cksum();
                builder.append_data(&mut hdr, name, data).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
        }
        let tgz_out = tmp.path().join("tgz_out");
        extract_targz_binaries(&tgz_path, &tgz_out, &["shamd", "shamctl"]).unwrap();
        assert_eq!(fs::read(tgz_out.join("shamd")).unwrap(), b"NEW_SHAMD_LINUX");
        assert_eq!(fs::read(tgz_out.join("shamctl")).unwrap(), b"NEW_SHAMCTL_LINUX");

        let linux_install = tmp.path().join("linux_install");
        fs::create_dir_all(&linux_install).unwrap();
        fs::write(linux_install.join("shamd"), b"OLD_SHAMD").unwrap();
        fs::write(linux_install.join("shamctl"), b"OLD_SHAMCTL").unwrap();

        replace_binaries_unix_style(&tgz_out, &linux_install, &["shamd", "shamctl"]).unwrap();
        assert_eq!(fs::read(linux_install.join("shamd")).unwrap(), b"NEW_SHAMD_LINUX");
        assert_eq!(fs::read(linux_install.join("shamctl")).unwrap(), b"NEW_SHAMCTL_LINUX");
    }
}
