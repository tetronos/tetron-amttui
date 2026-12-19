//! Long sessions with AMT: the console and boot media. Both are opened the same
//! way, need the same care for a lost connection, and allow one session each.

use crate::amt::{Target, Tools};
use crate::discover::{self, Limits, Search};
use crate::meshcmd::{self, Login, REDIRECTION_USER};
pub use crate::meshcmd::Session;
use crate::proc::Failed;
use std::io::{ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// What to open.
pub enum What {
    Console { cols: u16, rows: u16 },
    /// An image as a virtual CD, and one as a virtual floppy.
    Media { cd: PathBuf, floppy: PathBuf },
}

impl What {
    /// What `meshcmd` prints once it is open.
    fn started(&self) -> &'static str {
        match self {
            What::Console { .. } => "Started Serial-over-LAN...",
            What::Media { .. } => "Started IDER...",
        }
    }
}

pub enum NotOpen {
    /// We were asked to stop.
    Stopped,
    /// It may work later.
    Again(String),
    /// It will not work without the user.
    Never(String),
}

/// Find the machine by its certificate and open a session. Gives the session,
/// the address, and what came after the start message.
///
/// The login itself must have been checked before: AMT counts a wrong password
/// as an attack, and this may be called again and again.
pub fn open(target: &Target, tools: &Tools, limits: &Limits, what: &What, limit: Duration, stop: &dyn Fn() -> bool) -> Result<(Session, String, Vec<u8>), NotOpen> {
    // `meshcmd` would send the password with another user name.
    if target.user != REDIRECTION_USER {
        return Err(NotOpen::Never(format!("meshcmd can do this only for the AMT user {REDIRECTION_USER}, not for {}", target.user)));
    }
    let found = match (target.tls, target.fingerprint) {
        (true, None) => return Err(NotOpen::Never("no certificate accepted for this machine yet".into())),
        (true, Some(want)) => match discover::find(&target.addresses, want, limits) {
            Search::Found(a) => Some(a),
            Search::Nothing => None,
            Search::WrongCertificate { address, .. } => return Err(NotOpen::Again(format!("{address} shows a different certificate, password not sent"))),
        },
        (false, _) => target.addresses.iter().find(|a| discover::port_open(a, port(false), limits.connect)).cloned(),
    };
    let address = found.ok_or_else(|| NotOpen::Again("AMT not found".into()))?;
    let password = crate::hosts::read_password(&target.pass_file).map_err(NotOpen::Never)?;
    if stop() {
        return Err(NotOpen::Stopped);
    }
    let login = Login { address: &address, user: REDIRECTION_USER, password: &password, tls: target.tls };
    let started = match what {
        What::Console { cols, rows } => meshcmd::console(&tools.meshcmd, login, *cols, *rows),
        What::Media { cd, floppy } => meshcmd::media(&tools.meshcmd, login, cd, floppy),
    };
    let mut s = started.map_err(|e| match e {
        Failed::Start(m) => NotOpen::Never(m),
        Failed::TimeLimit(_) => NotOpen::Again("no answer".into()),
    })?;
    // It can hang for ever at "Connecting...".
    let end = Instant::now() + limit;
    let mark = what.started().as_bytes();
    let refused = || Err(NotOpen::Again("AMT did not open it. Another program may use it, AMT allows only one".into()));
    let mut head: Vec<u8> = vec![];
    loop {
        if stop() {
            return Err(NotOpen::Stopped);
        }
        if Instant::now() >= end {
            return Err(NotOpen::Again("no answer".into()));
        }
        match read(&mut s, Duration::from_millis(20)) {
            Got::Bytes(b) => head.extend(b),
            Got::Nothing => continue,
            Got::End => return refused(),
        }
        if let Some(at) = head.windows(mark.len()).position(|w| w == mark) {
            let rest = head.split_off(at + mark.len());
            // The password was read by now and does not have to stay on disk.
            s.secret = None;
            return Ok((s, address, rest));
        }
        // With boot media it says this, but does not end.
        if String::from_utf8_lossy(&head).contains("Disconnected") {
            return refused();
        }
    }
}

/// Port for the console and boot media, with and without TLS.
fn port(tls: bool) -> u16 {
    if tls { 16995 } else { 16994 }
}

pub enum Got {
    Bytes(Vec<u8>),
    Nothing,
    End,
}

/// Wait up to `limit` for output.
pub fn read(s: &mut Session, limit: Duration) -> Got {
    let mut p = libc::pollfd { fd: s.terminal.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid entry. A signal or an error only means "look again".
    unsafe { libc::poll(&mut p, 1, limit.as_millis() as i32) };
    let mut buf = [0u8; 8192];
    match s.terminal.read(&mut buf) {
        Ok(0) => Got::End,
        Ok(n) => Got::Bytes(buf[..n].to_vec()),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => Got::Nothing,
        // Linux reports an input/output error when the other side is closed.
        Err(_) => Got::End,
    }
}

/// Notices a dead connection.
///
/// When AMT is gone or has moved to another address, nobody tells `meshcmd`:
/// the connection just stays quiet, as it does with a machine that prints
/// nothing. But `meshcmd` sends a sign of life every 2 seconds, and Linux knows
/// whether the other side confirmed it.
pub struct Watch {
    pid: u32,
    port: u16,
    next: Instant,
    since: Option<Instant>,
}

impl Watch {
    pub fn new(pid: u32, tls: bool) -> Watch {
        Watch { pid, port: port(tls), next: Instant::now(), since: None }
    }

    /// Something arrived from the other side. This has to be told: during a
    /// transfer there is always unconfirmed data on the way, although the
    /// connection is as good as it can be.
    pub fn alive(&mut self) {
        self.since = None;
    }

    /// Was nothing confirmed for as long as `limit`? To be asked often.
    pub fn dead(&mut self, limit: Duration) -> bool {
        let now = Instant::now();
        if now < self.next {
            return false;
        }
        self.next = now + Duration::from_millis(500);
        let proc = format!("/proc/{}", self.pid);
        let sockets: Vec<String> = std::fs::read_dir(format!("{proc}/fd"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|f| std::fs::read_link(f.path()).ok()?.to_str()?.strip_prefix("socket:[")?.strip_suffix(']').map(str::to_string))
            .collect();
        let waiting = ["tcp", "tcp6"].iter().any(|t| std::fs::read_to_string(format!("{proc}/net/{t}")).is_ok_and(|t| unconfirmed(&t, &sockets, self.port)));
        if !waiting {
            self.since = None;
            return false;
        }
        now.duration_since(*self.since.get_or_insert(now)) >= limit
    }
}

/// Does one of these sockets hold data that the other side has not confirmed?
/// That is normal for a moment, and a sign of a dead connection if it stays.
/// `table` is `/proc/net/tcp`, see
/// https://www.kernel.org/doc/html/latest/networking/proc_net_tcp.html
fn unconfirmed(table: &str, sockets: &[String], port: u16) -> bool {
    table.lines().skip(1).any(|l| {
        // Number, local, remote, state, queues, timer, repeats, user, probes, socket.
        let f: Vec<&str> = l.split_whitespace().collect();
        f.len() > 9
            && f[2].ends_with(&format!(":{port:04X}"))
            && sockets.iter().any(|s| s == f[9])
            && !f[4].starts_with("00000000:")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A busy connection has unconfirmed data at every look. It once was taken
    /// for a dead one, and a machine lost its CD while it was starting.
    #[test]
    fn a_busy_connection_is_not_dead() {
        let mut w = Watch::new(0, true);
        let long_ago = Instant::now() - Duration::from_secs(60);
        w.since = Some(long_ago);
        w.alive();
        assert!(w.since.is_none());
    }

    #[test]
    fn data_without_a_confirmation() {
        let t = "head\n 0: 0100007F:1234 C700A8C0:4263 01 00000008:00000000 01:00000014 00000003 1000 0 777 2 0\n 1: 0100007F:1235 C700A8C0:4263 01 00000000:00000000 00:00000000 00000000 1000 0 888 2 0\n";
        let s = |n: &str| vec![n.to_string()];
        assert!(unconfirmed(t, &s("777"), 16995));
        // Another port, all confirmed, not ours.
        assert!(!unconfirmed(t, &s("777"), 16994) && !unconfirmed(t, &s("888"), 16995) && !unconfirmed(t, &s("999"), 16995));
    }
}
