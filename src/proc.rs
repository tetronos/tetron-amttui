//! Running outside programs (`meshcmd`, `curl`, `openssl`) with a time limit,
//! and the private folder that secrets live in while one of them runs.
//!
//! AMT connections hang now and then, and `meshcmd` has no time limit of its
//! own, so nothing in this program waits for another program without a limit.

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Most bytes kept from one program. A full AMT audit log is below 100 KB. The
/// limit protects our memory from a machine that never stops sending.
const OUTPUT_MAX: u64 = 4 * 1024 * 1024;

/// What a finished program left behind.
#[derive(Debug, Clone)]
pub struct Output {
    /// Exit code, or `None` if a signal ended it.
    pub code: Option<i32>,
    /// Standard output.
    pub out: String,
    /// Standard error.
    pub err: String,
}

/// Why there is no `Output`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failed {
    /// It could not be started, for example because it is not installed.
    Start(String),
    /// It was still running at the limit and was killed.
    TimeLimit(Duration),
}

/// Run a program to its end. `input` is written to its standard input, which is
/// how secrets are passed: unlike arguments, other users can not see it.
pub fn run(cmd: &mut Command, input: &[u8], limit: Duration) -> Result<Output, Failed> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let start = |e: std::io::Error| Failed::Start(format!("{name}: {e}"));
    let deadline = Instant::now() + limit;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so that the kill below also reaches any
        // process it started. One of those could hold the pipes open.
        .process_group(0)
        .spawn()
        .map_err(start)?;

    // Feed and drain in threads. Doing it in turn could block both sides: we
    // wait for it to read, it waits for us to read.
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = input.to_vec();
    thread::spawn(move || {
        // An error means it ended without reading everything, which is fine.
        let _ = stdin.write_all(&input);
    });
    let (tx, rx) = mpsc::channel();
    for (is_err, pipe) in [
        (false, Box::new(child.stdout.take().expect("stdout is piped")) as Box<dyn Read + Send>),
        (true, Box::new(child.stderr.take().expect("stderr is piped"))),
    ] {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut bytes = vec![];
            let _ = pipe.take(OUTPUT_MAX).read_to_end(&mut bytes);
            let _ = tx.send((is_err, String::from_utf8_lossy(&bytes).into_owned()));
        });
    }

    // Both pipes closing is the normal sign of the end, and needs no polling.
    let (mut out, mut err) = (String::new(), String::new());
    let mut in_time = true;
    for _ in 0..2 {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((true, text)) => err = text,
            Ok((false, text)) => out = text,
            Err(_) => {
                in_time = false;
                break;
            }
        }
    }
    // The pipes can close before the program ends, so the limit counts here too.
    while in_time {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Output { code: status.code(), out, err }),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => in_time = false,
        }
    }
    // SIGKILL and not SIGTERM: `meshcmd` can ignore SIGTERM. The child was not
    // waited for yet, so its number can not belong to another process.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.wait();
    Err(Failed::TimeLimit(limit))
}

/// A new folder only this user can open, deleted with its content on drop.
///
/// It lies below `XDG_RUNTIME_DIR` where there is one: that is memory, not
/// disk, so a password does not survive a crash and a restart.
///
/// The name holds our process number. If the program is killed, the next start
/// can tell that nobody uses the folder any more, see `sweep`.
pub struct PrivateDir(PathBuf);

const DIR_NAME: &str = "tetron-amttui-";

fn dir_base() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_dir()).unwrap_or_else(std::env::temp_dir)
}

/// Delete private folders of copies of this program that were killed, because
/// a password may be in them. Called once at the start.
pub fn sweep() {
    sweep_in(&dir_base());
}

fn sweep_in(base: &Path) {
    let me = unsafe { libc::getuid() };
    for e in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let name = e.file_name();
        let pid = name.to_str().and_then(|n| n.strip_prefix(DIR_NAME)?.split('-').next()?.parse::<u32>().ok());
        // `symlink_metadata`: only a real folder of this user, not a link.
        let ours = std::fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_dir() && m.uid() == me);
        if let Some(pid) = pid
            && ours
            && !Path::new(&format!("/proc/{pid}")).exists()
        {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

impl PrivateDir {
    pub fn new() -> std::io::Result<PrivateDir> {
        let mut name = dir_base().join(format!("{DIR_NAME}{}-XXXXXX", std::process::id())).as_os_str().as_bytes().to_vec();
        name.push(0);
        // mkdtemp picks a free name and creates the folder with mode 0700 in
        // one step, so nobody can put something in its place before us.
        if unsafe { libc::mkdtemp(name.as_mut_ptr().cast()) }.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        name.pop();
        Ok(PrivateDir(PathBuf::from(OsStr::from_bytes(&name))))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Write a new file with mode 0600 and give its full path.
    pub fn write(&self, name: &str, content: &[u8]) -> std::io::Result<PathBuf> {
        let path = self.0.join(name);
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(content)?;
        Ok(path)
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, input: &[u8], ms: u64) -> Result<Output, Failed> {
        run(Command::new("sh").args(["-c", script]), input, Duration::from_millis(ms))
    }

    #[test]
    fn output_input_and_exit_code() {
        let o = sh("cat; echo bad >&2; exit 3", b"hello", 5000).unwrap();
        assert_eq!((o.code, o.out.as_str(), o.err.as_str()), (Some(3), "hello", "bad\n"));
    }

    #[test]
    fn more_output_than_a_pipe_holds() {
        assert_eq!(sh("head -c 300000 /dev/zero", b"", 5000).unwrap().out.len(), 300_000);
    }

    #[test]
    fn a_hang_is_killed_even_if_it_ignores_sigterm() {
        // The sleep is a second process that keeps the pipes open.
        let t = Instant::now();
        assert!(matches!(sh("trap '' TERM; sleep 30; echo x", b"", 200), Err(Failed::TimeLimit(_))));
        assert!(t.elapsed() < Duration::from_secs(3));
        // Closed pipes but still running must not get past the limit either.
        assert!(matches!(sh("exec >&- 2>&-; sleep 30", b"", 200), Err(Failed::TimeLimit(_))));
    }

    #[test]
    fn missing_program() {
        let r = run(&mut Command::new("/no/such/program"), b"", Duration::from_secs(1));
        assert!(matches!(r, Err(Failed::Start(m)) if m.contains("/no/such/program")));
    }

    #[test]
    fn only_folders_of_dead_programs_are_swept() {
        let d = PrivateDir::new().unwrap();
        // Process numbers end far below this one.
        let (dead, alive, other) = ("tetron-amttui-4294967295-abc", format!("{DIR_NAME}{}-abc", std::process::id()), "something-else");
        for n in [dead, &alive, other] {
            std::fs::create_dir(d.path().join(n)).unwrap();
        }
        sweep_in(d.path());
        assert!(!d.path().join(dead).exists() && d.path().join(alive).exists() && d.path().join(other).exists());
    }

    #[test]
    fn private_dir_is_private_and_goes_away() {
        let d = PrivateDir::new().unwrap();
        let f = d.write("a", b"x").unwrap();
        assert_eq!(std::fs::metadata(d.path()).unwrap().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&f).unwrap().mode() & 0o777, 0o600);
        let p = d.path().to_path_buf();
        drop(d);
        assert!(!p.exists());
    }
}
