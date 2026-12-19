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
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// Versions this program was tested with, with the SHA-256 of the file.
/// Both can be built again byte for byte from the published sources.
const TESTED: [(&str, &str); 2] = [
    ("1.2.5 x86-64", "e2020878557cd6e6663c1681ac7d1bf7b424c946c664f966da6df2bd78551eed"),
    ("1.2.5 aarch64", "ae68c693ee1b3c133550bde8a9d2f7abd8a25ea50234a54a362b66e26cbef470"),
];

/// Said when there is no `meshcmd` at all.
pub const MISSING: &str = "the program meshcmd is missing. It makes the connections to Intel AMT.";

/// Where our own package puts it.
const OWN_FOLDER: &str = "/usr/lib/tetron-amttui";

/// The tested file for this kind of computer: name of the download and SHA-256.
/// It belongs to the release of this program, so both always fit together.
fn own_copy() -> Option<(String, &'static str)> {
    let i = match std::env::consts::ARCH {
        "x86_64" => 0,
        "aarch64" => 1,
        _ => return None,
    };
    let (version, file) = (env!("CARGO_PKG_VERSION"), std::env::consts::ARCH);
    Some((format!("https://github.com/tetronos/tetron-amttui/releases/download/v{version}/meshcmd-1.2.5-linux-{file}"), TESTED[i].1))
}

/// Where a downloaded copy is kept, or `None` without a home folder.
fn data_folder() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_DATA_HOME").map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".local/share"),
    };
    Some(base.join("tetron-amttui")).filter(|p| p.is_absolute())
}

/// Download the tested `meshcmd` for this computer into the folder of the user.
pub fn download(curl: &str) -> Result<Tool, String> {
    let (url, sum) = own_copy().ok_or("there is no tested meshcmd for this kind of computer")?;
    fetch(curl, &url, sum, &data_folder().ok_or("no HOME")?)
}

/// Get `url` as `folder/meshcmd`. The file only gets this name, and the right
/// to be started, after its checksum was found right.
fn fetch(curl: &str, url: &str, sum: &str, folder: &Path) -> Result<Tool, String> {
    std::fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let (part, path) = (folder.join(format!("meshcmd.{}.part", std::process::id())), folder.join("meshcmd"));
    let get = || {
        let o = proc::run(Command::new(curl).args(["-fsSL", "--retry", "2", "-o"]).arg(&part).arg(url), b"", Duration::from_secs(300))
            .map_err(|e| format!("{curl}: {e:?}"))?;
        if o.code != Some(0) {
            return Err(format!("{url}: {}", o.err.trim()));
        }
        if checksum(&part)? != sum {
            return Err(format!("{url}: wrong checksum, the file was not kept"));
        }
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755)).and_then(|()| std::fs::rename(&part, &path)).map_err(|e| format!("{}: {e}", path.display()))
    };
    let done = get();
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done.map(|()| Tool { path })
}

/// A `meshcmd` file that was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub path: PathBuf,
}

/// Find `meshcmd`: the given path, then the folder of our package, then a copy
/// that was downloaded before, then the PATH.
pub fn locate(given: Option<&Path>) -> Result<Tool, String> {
    // A path the user gave is used or refused, never silently replaced.
    if let Some(p) = given {
        // Absolute, because it is started from another folder.
        let path = std::fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()))?;
        return if path.is_file() { Ok(Tool { path }) } else { Err(format!("{}: not a file", p.display())) };
    }
    let from_path = std::env::var_os("PATH").unwrap_or_default();
    std::iter::once(PathBuf::from(OWN_FOLDER))
        .chain(data_folder())
        // An empty or relative PATH entry means "the current folder", which is
        // not a safe place to take a program from that gets a password.
        .chain(std::env::split_paths(&from_path).filter(|d| d.is_absolute()))
        .map(|d| d.join("meshcmd"))
        .find(|p| p.is_file())
        .map(|path| Tool { path })
        .ok_or_else(|| MISSING.into())
}

/// The name of the tested version this file is, or `None` for any other file.
/// The checksum is used because it costs less than starting it, and because it
/// also notices a changed file that still says the same version.
pub fn tested_version(tool: &Tool) -> Result<Option<&'static str>, String> {
    let sum = checksum(&tool.path)?;
    Ok(TESTED.iter().find(|(_, want)| *want == sum).map(|(name, _)| *name))
}

/// The SHA-256 of a file, in small hexadecimal digits.
fn checksum(path: &Path) -> Result<String, String> {
    let o = proc::run(Command::new("openssl").args(["dgst", "-sha256", "-r"]).arg(path), b"", Duration::from_secs(10))
        .map_err(|e| format!("{e:?}"))?;
    let sum = o.out.split_whitespace().next().unwrap_or_default();
    if o.code != Some(0) || sum.len() != 64 {
        return Err(format!("no checksum for {}: {}", path.display(), o.err.trim()));
    }
    Ok(sum.into())
}

/// The end of a `meshcmd` file. The length of the script is in the 4 bytes
/// before it, big endian, and the script before that.
const MARKER: [u8; 16] = [0xB9, 0x96, 0x01, 0x58, 0x80, 0x54, 0x4A, 0x19, 0xB7, 0xF7, 0xE9, 0xBE, 0x44, 0x91, 0x4C, 0x18];

/// A copy of the tested `meshcmd` whose MeshCommander page listens on one
/// address only. `None`: it is another version, about which we know nothing.
pub fn only_at(tool: &Tool, ip: std::net::Ipv4Addr) -> Result<Option<Vec<u8>>, String> {
    if tested_version(tool)?.is_none() {
        return Ok(None);
    }
    let file = std::fs::read(&tool.path).map_err(|e| format!("{}: {e}", tool.path.display()))?;
    with_address(&file, ip).map(Some).ok_or_else(|| "the script in meshcmd is not as expected".into())
}

fn with_address(file: &[u8], ip: std::net::Ipv4Addr) -> Option<Vec<u8>> {
    const LISTEN: &[u8] = b"webServer.listen(settings.localport);";
    let (rest, len) = file.strip_suffix(&MARKER)?.split_last_chunk::<4>()?;
    let (program, script) = rest.split_at_checked(rest.len().checked_sub(u32::from_be_bytes(*len) as usize)?)?;
    let mut places = script.windows(LISTEN.len()).enumerate().filter(|(_, w)| *w == LISTEN);
    let (Some((at, _)), None) = (places.next(), places.next()) else { return None };
    let new = format!("webServer.listen({{ port: settings.localport, host: '{ip}' }});");
    let script = [&script[..at], new.as_bytes(), &script[at + LISTEN.len()..]].concat();
    Some([program, &script, &u32::try_from(script.len()).ok()?.to_be_bytes(), &MARKER].concat())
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
    fn only_the_listen_address_is_changed() {
        let file = |script: &[u8]| [b"PROGRAM", script, &(script.len() as u32).to_be_bytes(), &MARKER].concat();
        let ip = [10, 77, 0, 5].into();
        let want = file(b"a; webServer.listen({ port: settings.localport, host: '10.77.0.5' }); b");
        assert_eq!(with_address(&file(b"a; webServer.listen(settings.localport); b"), ip), Some(want));
        // Not there, there twice, or no script at all: nothing is guessed.
        assert_eq!(with_address(&file(b"a; b"), ip), None);
        assert_eq!(with_address(&file(b"webServer.listen(settings.localport);webServer.listen(settings.localport);"), ip), None);
        assert_eq!(with_address(b"PROGRAM", ip), None);
        assert_eq!(only_at(&fake(), ip), Ok(None));
    }

    #[test]
    fn a_download_is_only_kept_with_the_right_checksum() {
        let dir = PrivateDir::new().unwrap();
        let from = dir.write("source", b"#!/bin/sh\n").unwrap();
        let (url, to) = (format!("file://{}", from.display()), dir.path().join("a/b"));
        let left = || std::fs::read_dir(&to).unwrap().count();
        assert!(fetch("curl", &url, TESTED[0].1, &to).unwrap_err().contains("wrong checksum"));
        assert_eq!(left(), 0);
        assert!(fetch("curl", "file:///no/such/file", TESTED[0].1, &to).is_err());
        let tool = fetch("curl", &url, &checksum(&from).unwrap(), &to).unwrap();
        assert_eq!((left(), tool.path.metadata().unwrap().permissions().mode() & 0o777), (1, 0o755));
        // A bad download later does not harm the good copy.
        assert!(fetch("curl", &url, TESTED[0].1, &to).is_err());
        assert_eq!(checksum(&tool.path), checksum(&from));
    }

    #[test]
    fn an_unknown_file_is_not_a_tested_version() {
        assert_eq!(tested_version(&fake()), Ok(None));
        assert!(locate(Some(Path::new("/no/such/meshcmd"))).is_err());
    }
}
