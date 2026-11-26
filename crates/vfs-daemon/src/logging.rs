use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use sync_core::pipeline::trash::format_utc_date;
use tracing_subscriber::fmt::MakeWriter;

const LOG_RETENTION_DAYS: i64 = 7;

struct DailyState {
    dir: PathBuf,
    current_date: String,
    file: Option<File>,
}

impl DailyState {
    fn open_for_today(&mut self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let today = format_utc_date(now);
        if self.current_date == today && self.file.is_some() {
            return;
        }
        let _ = fs::create_dir_all(&self.dir);
        let path = self.dir.join(format!("shamd.{today}.log"));
        self.file = OpenOptions::new().create(true).append(true).open(path).ok();
        self.current_date = today;
        prune_old_logs(&self.dir, now);
    }
}

fn prune_old_logs(dir: &Path, now_sec: i64) {
    let cutoff = now_sec.saturating_sub(LOG_RETENTION_DAYS * 86_400);
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("shamd.") || !name.ends_with(".log") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(now_sec);
            if mtime < cutoff {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

#[derive(Clone)]
pub struct DailyLogMakeWriter {
    state: Arc<Mutex<DailyState>>,
    also_stderr: bool,
}

impl DailyLogMakeWriter {
    pub fn new(log_dir: PathBuf, also_stderr: bool) -> Self {
        let mut st = DailyState {
            dir: log_dir,
            current_date: String::new(),
            file: None,
        };
        st.open_for_today();
        Self {
            state: Arc::new(Mutex::new(st)),
            also_stderr,
        }
    }
}

pub struct DailyLogGuard {
    state: Arc<Mutex<DailyState>>,
    also_stderr: bool,
}

impl Write for DailyLogGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.also_stderr {
            let _ = io::stderr().write_all(buf);
        }
        if let Ok(mut st) = self.state.lock() {
            st.open_for_today();
            if let Some(ref mut f) = st.file {
                let _ = f.write_all(buf);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.also_stderr {
            let _ = io::stderr().flush();
        }
        if let Ok(mut st) = self.state.lock() {
            if let Some(ref mut f) = st.file {
                let _ = f.flush();
            }
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for DailyLogMakeWriter {
    type Writer = DailyLogGuard;

    fn make_writer(&'a self) -> Self::Writer {
        DailyLogGuard {
            state: Arc::clone(&self.state),
            also_stderr: self.also_stderr,
        }
    }
}

pub fn init_logging(log_dir: PathBuf, foreground: bool) {
    let also_stderr = cfg!(not(windows)) || foreground;
    let writer = DailyLogMakeWriter::new(log_dir, also_stderr);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .with_ansi(also_stderr)
        .with_writer(writer)
        .init();
}
