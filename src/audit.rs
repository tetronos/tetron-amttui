//! The record of every change made to a machine or to the list of machines:
//! `~/.local/state/tetron-amttui/audit.log`, one line each, without secrets.

use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// `~/.local/state/tetron-amttui`, or below `XDG_STATE_HOME` if set.
pub fn state_dir() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".local/state"),
    };
    Some(base.join("tetron-amttui"))
}

/// Add one line. A change must not be made when this fails, so that none goes
/// unrecorded.
pub fn record(dir: &Path, machine: &str, line: &str) -> Result<(), String> {
    let path = dir.join("audit.log");
    let fail = |e: std::io::Error| format!("audit log {}: {e}", path.display());
    DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(fail)?;
    let mut f = OpenOptions::new().create(true).append(true).mode(0o600).open(&path).map_err(fail)?;
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    // Text of a machine can be part of it. It must not be able to add a line.
    let line: String = line.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    // One write, so that two copies of the program do not mix their lines.
    f.write_all(format!("ts={ts} machine={machine} {line}\n").as_bytes()).map_err(fail)
}
