//! `backup` (`services/backup.py`): a nightly copy with SQLite's online backup, never a raw copy of a live file.
//! The restore test (`backup --verify`) stays in Python: it applies migrations to the restored copy.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use jobpipe_core::clock::Clock;
use jobpipe_core::{Error, Result};
use rusqlite::Connection;

const UPLOAD_LIMIT: Duration = Duration::from_secs(600);

fn io(what: &Path) -> impl Fn(std::io::Error) -> Error {
    move |e| Error::Invalid(format!("{}: {e}", what.display()))
}

/// The backups in a folder, oldest first (the name holds the time).
pub fn list(dir: &Path) -> Vec<PathBuf> {
    let name_ok = |p: &PathBuf| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        name.starts_with("jobpipe-") && name.ends_with(".db")
    };
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(name_ok)
        .collect();
    out.sort();
    out
}

pub fn backup(conn: &Connection, dir: &Path, clock: &dyn Clock, keep: usize) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).map_err(io(dir))?;
    let path = dir.join(format!("jobpipe-{}.db", clock.now().strftime("%Y%m%d-%H%M%S")));
    conn.backup("main", &path, None::<fn(rusqlite::backup::Progress)>)?;
    let copy = Connection::open(&path)?;
    let verdict: String = copy.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if verdict != "ok" {
        return Err(Error::Invalid(format!(
            "backup {} failed its integrity check",
            path.display()
        )));
    }
    drop(copy);
    let all = list(dir);
    if keep > 0 && all.len() > keep {
        for old in &all[..all.len() - keep] {
            std::fs::remove_file(old).map_err(io(old))?;
        }
    }
    Ok(path)
}

/// Runs the configured upload command (an encrypt-and-copy script). It gets ten minutes.
pub fn upload(path: &Path, cmd: &[String]) -> Result<()> {
    let args: Vec<String> = cmd
        .iter()
        .map(|p| p.replace("{path}", &path.to_string_lossy()))
        .collect();
    let Some((program, rest)) = args.split_first() else {
        return Err(Error::Config("settings.yaml: backup.upload_cmd is empty".into()));
    };
    let mut child = Command::new(program)
        .args(rest)
        .stdin(Stdio::null())
        .spawn()
        .map_err(io(Path::new(program)))?;
    let start = Instant::now();
    loop {
        match child.try_wait().map_err(io(Path::new(program)))? {
            Some(status) if status.success() => return Ok(()),
            Some(status) => return Err(Error::Invalid(format!("the upload command ended with {status}"))),
            None if start.elapsed() > UPLOAD_LIMIT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Invalid("the upload command took over 10 minutes".into()));
            }
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}
