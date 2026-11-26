use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
const DEFAULT_SOCKET: &str = "/tmp/sham-demo/sham.sock";
#[cfg(windows)]
const DEFAULT_SOCKET: &str = r"\\.\pipe\sham";

#[derive(Debug, Parser)]
#[command(name = "shamctl", about = "Control CLI for shamd")]
struct Cli {
    #[arg(long, env = "SHAM_SOCKET", default_value = DEFAULT_SOCKET)]
    socket: PathBuf,
    #[arg(long)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Status,
    Reconcile {
        #[arg(long)]
        dry_run: bool,
    },
    Pin { path: String },
    Unpin { path: String },
    Hydrate { path: String },
    Dehydrate { path: String },
    Hold { path: String },
    ReleaseHold { path: String },
    Watch,
    ApproveDelete,
    NukeRebuild,
    Shutdown,
}

#[cfg(unix)]
fn connect_ipc(path: &Path) -> std::io::Result<Box<dyn ReadWrite>> {
    let s = std::os::unix::net::UnixStream::connect(path)?;
    Ok(Box::new(s))
}

#[cfg(windows)]
fn connect_ipc(path: &Path) -> std::io::Result<Box<dyn ReadWrite>> {
    let f = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    Ok(Box::new(f))
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

fn main() {
    let cli = Cli::parse();
    let is_watch = matches!(cli.command, Command::Watch);

    let payload: Value = match cli.command {
        Command::Status => json!({ "cmd": "status" }),
        Command::Reconcile { dry_run } => json!({ "cmd": "reconcile", "dry_run": dry_run }),
        Command::Pin { path } => json!({ "cmd": "pin", "path": path }),
        Command::Unpin { path } => json!({ "cmd": "unpin", "path": path }),
        Command::Hydrate { path } => json!({ "cmd": "hydrate", "path": path }),
        Command::Dehydrate { path } => json!({ "cmd": "dehydrate", "path": path }),
        Command::Hold { path } => json!({ "cmd": "hold", "path": path }),
        Command::ReleaseHold { path } => json!({ "cmd": "release-hold", "path": path }),
        Command::Watch => json!({ "cmd": "watch" }),
        Command::ApproveDelete => json!({ "cmd": "approve-delete" }),
        Command::NukeRebuild => json!({ "cmd": "nuke-rebuild" }),
        Command::Shutdown => json!({ "cmd": "shutdown" }),
    };

    let mut stream = match connect_ipc(&cli.socket) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("failed to connect to {}: {e}", cli.socket.display());
            std::process::exit(1);
        }
    };

    let line = format!("{payload}\n");
    if let Err(e) = stream.write_all(line.as_bytes()) {
        eprintln!("write failed: {e}");
        std::process::exit(1);
    }
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    if is_watch {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        for next_line in reader.lines() {
            match next_line {
                Ok(l) => {
                    let _ = writeln!(out, "{l}");
                    let _ = out.flush();
                }
                Err(_) => break,
            }
        }
        return;
    }

    let mut resp_line = String::new();
    if let Err(e) = reader.read_line(&mut resp_line) {
        eprintln!("read failed: {e}");
        std::process::exit(1);
    }

    if cli.json {
        print!("{resp_line}");
    } else if let Ok(v) = serde_json::from_str::<Value>(&resp_line) {
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or(resp_line));
        if !v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
            std::process::exit(2);
        }
    } else {
        print!("{resp_line}");
    }
}
