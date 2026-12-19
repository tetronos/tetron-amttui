//! The only file that starts `meshcmd`, the AMT command line program of the
//! MeshCentral project (https://github.com/Ylianst/MeshCentral).
//!
//! Its output is written for people and can change with any version. Keeping
//! every use of it here limits what has to be looked at after an update.
//!
//! Two habits of `meshcmd` decide how it is called:
//! - A password on its command line would be visible to every user in `ps`. It
//!   also takes its settings from a file (`--actionfile`), so we use that.
//! - Without `--actionfile` it would read `meshaction.txt` from the current
//!   folder. It is always started in an empty folder of our own.

use crate::proc::{self, Failed, PrivateDir};
use std::path::{Path, PathBuf};
use std::fs::File;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// Versions this program was tested with, with the SHA-256 of the file.
/// Both can be built again byte for byte from the published sources.
const TESTED: [(&str, &str); 2] = [
    ("1.2.5 x86-64", "e2020878557cd6e6663c1681ac7d1bf7b424c946c664f966da6df2bd78551eed"),
    ("1.2.5 aarch64", "ae68c693ee1b3c133550bde8a9d2f7abd8a25ea50234a54a362b66e26cbef470"),
];

/// Where our own package puts it.
const OWN_FOLDER: &str = "/usr/lib/tetron-amttui";

/// A `meshcmd` file that was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub path: PathBuf,
}

/// Find `meshcmd`: the given path, then our own folder, then the PATH.
pub fn locate(given: Option<&Path>) -> Result<Tool, String> {
    // A path the user gave is used or refused, never silently replaced.
    if let Some(p) = given {
        // Absolute, because it is started from another folder.
        let path = std::fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()))?;
        return if path.is_file() { Ok(Tool { path }) } else { Err(format!("{}: not a file", p.display())) };
    }
    let from_path = std::env::var_os("PATH").unwrap_or_default();
    std::iter::once(PathBuf::from(OWN_FOLDER))
        // An empty or relative PATH entry means "the current folder", which is
        // not a safe place to take a program from that gets a password.
        .chain(std::env::split_paths(&from_path).filter(|d| d.is_absolute()))
        .map(|d| d.join("meshcmd"))
        .find(|p| p.is_file())
        .map(|path| Tool { path })
        .ok_or_else(|| "the program meshcmd is missing. It makes the connections to AMT and is a separate download:\nhttps://tetronos.github.io/tetron-amttui/howto.html#software\n(looked in /usr/lib/tetron-amttui and the PATH)".into())
}

/// The name of the tested version this file is, or `None` for any other file.
/// The checksum is used because it costs less than starting it, and because it
/// also notices a changed file that still says the same version.
pub fn tested_version(tool: &Tool) -> Result<Option<&'static str>, String> {
    let o = proc::run(Command::new("openssl").args(["dgst", "-sha256", "-r"]).arg(&tool.path), b"", Duration::from_secs(10))
        .map_err(|e| format!("{e:?}"))?;
    let sum = o.out.split_whitespace().next().unwrap_or_default();
    if o.code != Some(0) || sum.len() != 64 {
        return Err(format!("no checksum for {}: {}", tool.path.display(), o.err.trim()));
    }
    Ok(TESTED.iter().find(|(_, want)| *want == sum).map(|(name, _)| *name))
}

/// What it can be asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Power,
    Features,
    EventLog,
    /// Changes the machine. `flag` is the option for the power change, `boot`
    /// the device for the next start, once.
    SetPower { flag: &'static str, boot: Option<&'static str> },
}

impl Action {
    /// The name in the action file. It must be lower case.
    fn name(self) -> &'static str {
        match self {
            Action::Power | Action::SetPower { .. } => "amtpower",
            Action::Features => "amtfeatures",
            Action::EventLog => "amteventlog",
        }
    }
}

/// Who to talk to and how to log in.
#[derive(Clone, Copy)]
pub struct Login<'a> {
    pub address: &'a str,
    pub user: &'a str,
    pub password: &'a str,
    pub tls: bool,
}

/// What `meshcmd` gave back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Text(String),
    /// `Error, status 600.` It says this for a wrong password, a closed port
    /// and no answer alike, so the caller has to find out which one it is.
    Unclear,
}

/// Text as a JSON string. Only the quote, the backslash and control characters
/// need to be escaped.
fn json(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c < ' ' => out += &format!("\\u{:04x}", c as u32),
            c => out.push(c),
        }
    }
    out + "\""
}

/// A private folder with the action file. The password is in it, so it should
/// be dropped as soon as `meshcmd` does not need it any more.
fn action_file(login: Login, action: &str, more: &str) -> Result<(PrivateDir, PathBuf), Failed> {
    let settings = format!(
        "{{\"action\":{},\"hostname\":{},\"username\":{},\"password\":{},\"tls\":{}{more}}}",
        json(action),
        json(login.address),
        json(login.user),
        json(login.password),
        login.tls
    );
    let dir = PrivateDir::new().map_err(|e| Failed::Start(format!("private folder: {e}")))?;
    let file = dir.write("action.json", settings.as_bytes()).map_err(|e| Failed::Start(format!("action file: {e}")))?;
    Ok((dir, file))
}

/// The only user `meshcmd` logs in as for the console and for boot media,
/// whatever it is told (a bug in version 1.2.5).
pub const REDIRECTION_USER: &str = "admin";

/// A console or boot media session of `meshcmd` in a pseudo-terminal.
pub struct Session {
    child: Child,
    pub terminal: File,
    /// Holds the password. Drop it when the session has started.
    pub secret: Option<PrivateDir>,
}

/// Start a console session. It prints when it is open.
pub fn console(tool: &Tool, login: Login, cols: u16, rows: u16) -> Result<Session, Failed> {
    start(tool, action_file(login, "amtterm", "")?, cols, rows)
}

/// Start to serve two image files as a virtual CD and a virtual floppy. The
/// machine sees them at once, also while it runs.
pub fn media(tool: &Tool, login: Login, cd: &Path, floppy: &Path) -> Result<Session, Failed> {
    let text = |p: &Path| p.to_str().map(json).ok_or_else(|| Failed::Start(format!("{}: the name is not valid text", p.display())));
    // `timeout` is how long AMT keeps the session without hearing from us, in
    // milliseconds, at most 16 bits. The usual 30000 is short for a network
    // port that restarts. `meshcmd` also ends by itself when nothing was read
    // for as many seconds, which is 18 hours.
    let more = format!(",\"iderstart\":\"onreboot\",\"timeout\":65535,\"cdrom\":{},\"floppy\":{}", text(cd)?, text(floppy)?);
    start(tool, action_file(login, "amtider", &more)?, 80, 24)
}

fn start(tool: &Tool, (dir, file): (PrivateDir, PathBuf), cols: u16, rows: u16) -> Result<Session, Failed> {
    let mut cmd = Command::new(&tool.path);
    cmd.arg("--actionfile").arg(&file).current_dir(dir.path());
    let (child, terminal) = proc::spawn_in_pty(&mut cmd, cols, rows).map_err(|e| Failed::Start(format!("{}: {e}", tool.path.display())))?;
    Ok(Session { child, terminal, secret: Some(dir) })
}

impl Session {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

/// The end of a session: politely, then for sure. `meshcmd` can ignore SIGTERM.
impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: the process was not waited for, so the number is still its.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Run one short action and wait for its end.
pub fn run(tool: &Tool, login: Login, action: Action, limit: Duration) -> Result<Reply, Failed> {
    // The folder lives until the end of this function, and with it the file
    // that holds the password.
    let (dir, file) = action_file(login, action.name(), "")?;
    let mut cmd = Command::new(&tool.path);
    cmd.arg("--actionfile").arg(&file).current_dir(dir.path());
    // It takes these two only as arguments, not from the file. They are no
    // secret. Without a flag it would only read the power state.
    if let Action::SetPower { flag, boot } = action {
        cmd.arg(flag);
        if let Some(device) = boot {
            cmd.args(["--bootdevice", device]);
        }
    }
    let o = proc::run(&mut cmd, b"", limit)?;
    // The exit code is not looked at: it can be 1 after a good answer.
    let text = format!("{}{}", o.out, o.err).replace('\r', "");
    Ok(if text.contains("status 600") || text.trim().is_empty() { Reply::Unclear } else { Reply::Text(text) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake() -> Tool {
        locate(Some(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-meshcmd.sh")))).unwrap()
    }

    // The fake picks what to do from the user name, see its first lines.
    fn ask(user: &str, action: Action, ms: u64) -> Result<Reply, Failed> {
        let login = Login { address: "192.0.2.199", user, password: "s3cret\"\\Pw", tls: true };
        run(&fake(), login, action, Duration::from_millis(ms))
    }

    #[test]
    fn password_is_only_in_the_private_file() {
        // The fake refuses if the password is in its arguments or environment,
        // or if the file can be read by others. It echoes the file back.
        let Ok(Reply::Text(t)) = ask("echo", Action::Power, 5000) else { panic!() };
        assert!(t.contains(r#""password":"s3cret\"\\Pw""#), "{t}");
        assert!(t.contains(r#""action":"amtpower","hostname":"192.0.2.199""#), "{t}");
        // And nothing is left on disk.
        let file = t.lines().find_map(|l| l.strip_prefix("file ")).unwrap();
        assert!(!Path::new(file).exists());
    }

    #[test]
    fn exit_code_one_after_a_good_answer() {
        assert!(matches!(ask("admin", Action::EventLog, 5000), Ok(Reply::Text(t)) if t.contains("USB resource")));
    }

    #[test]
    fn refusal_and_hang() {
        assert_eq!(ask("status600", Action::Power, 5000), Ok(Reply::Unclear));
        assert_eq!(ask("silent", Action::Power, 5000), Ok(Reply::Unclear));
        assert!(matches!(ask("hang", Action::Power, 300), Err(Failed::TimeLimit(_))));
    }

    #[test]
    fn an_unknown_file_is_not_a_tested_version() {
        assert_eq!(tested_version(&fake()), Ok(None));
        assert!(locate(Some(Path::new("/no/such/meshcmd"))).is_err());
    }
}
