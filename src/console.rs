//! The text console of a machine: serial over LAN (SOL).
//!
//! `meshcmd` runs in a pseudo-terminal, and a terminal emulator turns its
//! output into a grid of cells plus scrollback. Output of the machine is never
//! trusted: it does not reach the real terminal as bytes, only as cells. The
//! emulator sends no replies either, so output can not make us type.
//!
//! A dropped connection is normal with AMT, most of all during a restart, which
//! is when the console is most wanted. So the session is opened again and again
//! until the user closes it. The old text stays, and a line of our own marks
//! the gap.
//!
//! Keystrokes are never logged.

use crate::amt::{Target, Tools};
use crate::discover::{self, Limits, Search};
use crate::meshcmd::{self, CONSOLE_STARTED, CONSOLE_USER, Login, Session};
use crate::proc::Failed;
use std::io::{ErrorKind, Read, Write};
use std::num::NonZeroU16;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub cols: NonZeroU16,
    pub rows: NonZeroU16,
    /// Lines that are kept.
    pub scrollback: usize,
    /// Time for `meshcmd` to open the session. It has no limit of its own.
    pub open: Duration,
    /// A connection on which nothing was acknowledged for this long is dead.
    pub silent: Duration,
    /// Wait before the next attempt: at first, and at most.
    pub retry: (Duration, Duration),
}

impl Default for Settings {
    /// 100x31: many BIOS setup screens have this size on a serial port, and
    /// 80x24 fits inside.
    fn default() -> Settings {
        const COLS: NonZeroU16 = NonZeroU16::new(100).unwrap();
        const ROWS: NonZeroU16 = NonZeroU16::new(31).unwrap();
        let s = Duration::from_secs;
        Settings { cols: COLS, rows: ROWS, scrollback: 50_000, open: s(15), silent: s(10), retry: (s(1), s(10)) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Being opened, for the n-th time since it was open last.
    Opening { tries: u32 },
    Open { address: String, since: Instant },
    /// Not open, and tried again soon.
    Waiting { tries: u32, why: String },
    /// Closed on purpose for a power change.
    Paused,
    /// Will not work without the user.
    Failed(String),
}

struct Shared {
    parser: Mutex<vt100::Parser>,
    state: Mutex<State>,
    /// Something changed since the last look.
    dirty: AtomicBool,
    /// Text of the machine arrived since the session was opened.
    heard: AtomicBool,
    stop: AtomicBool,
    pause: AtomicBool,
}

/// A lock is only poisoned if another thread panicked. The content is still
/// good enough to show.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn set(&self, s: State) {
        *lock(&self.state) = s;
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn show(&self, mut bytes: &[u8]) {
        let mut p = lock(&self.parser);
        // A boot menu or a login clears the screen. The emulator would forget
        // what was visible, often the last words before a restart.
        while let Some((at, len)) = next_clear(bytes) {
            p.process(&bytes[..at]);
            keep_visible(&mut p);
            p.process(&bytes[at..at + len]);
            bytes = &bytes[at + len..];
        }
        p.process(bytes);
        drop(p);
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// A line of our own between the text of the machine. It resets the look
    /// and the screen mode first, because the machine can have stopped anywhere.
    fn note(&self, text: &str) {
        self.show(format!("\x1b[?1049l\x1b[0m\x1b[r\x1b[999;1H\r\n--- {text} ---\r\n").as_bytes());
    }

    fn should_end(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.pause.load(Ordering::Relaxed)
    }
}

/// Where the screen is cleared next: the position and the length of the sequence.
fn next_clear(bytes: &[u8]) -> Option<(usize, usize)> {
    // The first one is what GRUB sends.
    [&b"\x1b[H\x1b[J"[..], b"\x1b[2J", b"\x1bc"]
        .iter()
        .filter_map(|c| bytes.windows(c.len()).position(|w| w == *c).map(|at| (at, c.len())))
        .min()
}

/// Move the visible text up into the kept lines.
fn keep_visible(p: &mut vt100::Parser) {
    let s = p.screen();
    if s.alternate_screen() {
        return;
    }
    let used = s.rows(0, s.size().1.get()).collect::<Vec<_>>().iter().rposition(|l| !l.trim().is_empty()).map_or(0, |i| i + 1);
    // To the last row, up by as many lines as are used, and back.
    p.process(format!("\x1b7\x1b[999;1H{}\x1b8", "\n".repeat(used)).as_bytes());
}

/// Keystrokes that may wait. More are dropped: the screens must never block.
const INPUT_QUEUE: usize = 1024;

pub struct Console {
    shared: Arc<Shared>,
    input: SyncSender<Vec<u8>>,
    thread: Option<JoinHandle<()>>,
}

impl Console {
    /// Open the console of a machine whose login was checked before. It works
    /// in its own thread.
    pub fn open(target: Target, tools: Tools, limits: Limits, settings: Settings) -> Console {
        let (c, rx) = Console::new(&settings);
        let shared = c.shared.clone();
        let thread = thread::spawn(move || work(&target, &tools, &limits, &settings, &shared, &rx));
        Console { thread: Some(thread), ..c }
    }

    fn new(s: &Settings) -> (Console, Receiver<Vec<u8>>) {
        let shared = Shared {
            parser: Mutex::new(vt100::Parser::new(s.rows, s.cols, s.scrollback)),
            state: Mutex::new(State::Opening { tries: 1 }),
            dirty: AtomicBool::new(true),
            heard: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            pause: AtomicBool::new(false),
        };
        let (input, rx) = sync_channel(INPUT_QUEUE);
        (Console { shared: Arc::new(shared), input, thread: None }, rx)
    }

    /// A console without a connection, for tests of the screens. It shows
    /// `output`, and the receiver gets what is typed.
    pub fn fake(output: &[u8]) -> (Console, Receiver<Vec<u8>>) {
        let (c, rx) = Console::new(&Settings::default());
        c.shared.show(output);
        c.shared.heard.store(true, Ordering::Relaxed);
        c.shared.set(State::Open { address: "192.0.2.1".into(), since: Instant::now() });
        (c, rx)
    }

    pub fn state(&self) -> State {
        lock(&self.shared.state).clone()
    }

    pub fn is_open(&self) -> bool {
        matches!(*lock(&self.shared.state), State::Open { .. })
    }

    /// Did the machine print anything in this session?
    pub fn heard(&self) -> bool {
        self.shared.heard.load(Ordering::Relaxed)
    }

    /// True once after something changed.
    pub fn take_dirty(&self) -> bool {
        self.shared.dirty.swap(false, Ordering::Relaxed)
    }

    pub fn screen(&self) -> MutexGuard<'_, vt100::Parser> {
        lock(&self.shared.parser)
    }

    /// Type. Dropped while the session is not open: keys for a machine that is
    /// away must not arrive later, in front of something else.
    ///
    /// Only ASCII without the zero byte can be sent. Anything else makes
    /// `meshcmd` 1.2.5 send a wrong character and end. It is left out, and
    /// `false` says that this happened.
    pub fn send(&self, mut bytes: Vec<u8>) -> bool {
        let all = bytes.len();
        bytes.retain(|b| (1..0x80).contains(b));
        let complete = bytes.len() == all;
        if !bytes.is_empty() && self.is_open() {
            let _ = self.input.try_send(bytes);
        }
        complete
    }

    /// Close the session before a power change, and open it again after. AMT
    /// can refuse to turn a machine off while a session is open.
    pub fn pause(&self, on: bool) {
        self.shared.pause.store(on, Ordering::Relaxed);
    }

    /// Move the view, positive into the past. The emulator limits it.
    pub fn scroll(&self, by: isize) {
        let mut p = self.screen();
        let to = p.screen().scrollback().saturating_add_signed(by);
        p.screen_mut().set_scrollback(to);
    }

    pub fn scrolled(&self) -> usize {
        self.screen().screen().scrollback()
    }

    /// All lines, the oldest first.
    pub fn text(&self) -> Vec<String> {
        let mut p = self.screen();
        let back = p.screen().scrollback();
        let (rows, cols) = p.screen().size();
        let rows = usize::from(rows.get());
        p.screen_mut().set_scrollback(usize::MAX);
        let mut left = p.screen().scrollback();
        let mut out: Vec<String> = vec![];
        loop {
            p.screen_mut().set_scrollback(left);
            let page: Vec<String> = p.screen().rows(0, cols.get()).collect();
            if left == 0 {
                out.extend(page);
                break;
            }
            // The view above the live screen starts with `left` old lines.
            let n = left.min(rows);
            out.extend(page.into_iter().take(n));
            left -= n;
        }
        p.screen_mut().set_scrollback(back);
        while out.last().is_some_and(|l| l.trim().is_empty()) {
            out.pop();
        }
        out
    }

    /// Ask it to end. `finished` tells when it has.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }

    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

/// How a session ended.
enum End {
    /// It was open for a while.
    Lost(&'static str),
    /// It never opened.
    NotOpened(String),
    /// We ended it.
    Ours,
    /// Trying again does not help.
    Never(String),
}

const TICK: Duration = Duration::from_millis(20);

/// `HH:MM:SS` local time. The standard library has no time zones.
fn clock() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as libc::time_t;
    // SAFETY: `tm` is plain data, and localtime_r only writes into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&now, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// Keep a session open until the user closes it.
fn work(target: &Target, tools: &Tools, limits: &Limits, settings: &Settings, shared: &Shared, input: &Receiver<Vec<u8>>) {
    // `meshcmd` would send the password with another user name. It would be
    // refused, and AMT would count it as an attack.
    if target.user != CONSOLE_USER {
        return shared.set(State::Failed(format!("meshcmd can open the console only for the AMT user {CONSOLE_USER}, not for {}", target.user)));
    }
    // Every second counts after a restart, so one look at the certificate has
    // to do. The text of the first seconds is lost with a longer search.
    let limits = Limits { settle: Duration::ZERO, ..*limits };
    let (mut tries, mut gap) = (0, false);
    while !shared.stop.load(Ordering::Relaxed) {
        if shared.pause.load(Ordering::Relaxed) {
            if *lock(&shared.state) != State::Paused {
                shared.set(State::Paused);
            }
            thread::sleep(TICK);
            tries = 0;
            continue;
        }
        tries += 1;
        shared.set(State::Opening { tries });
        let why = match session(target, tools, &limits, settings, shared, input, gap) {
            End::Never(why) => return shared.set(State::Failed(why)),
            End::NotOpened(why) => why,
            End::Ours => {
                if !shared.stop.load(Ordering::Relaxed) {
                    shared.note(&format!("closed for a power change {}", clock()));
                    gap = true;
                }
                continue;
            }
            End::Lost(why) => {
                shared.note(&format!("connection lost {}, {why}, opening it again", clock()));
                (tries, gap) = (0, true);
                why.to_string()
            }
        };
        shared.set(State::Waiting { tries, why });
        let pause = (settings.retry.0 * 2u32.pow(tries.min(8))).min(settings.retry.1);
        let until = Instant::now() + if tries == 0 { settings.retry.0 } else { pause };
        while Instant::now() < until && !shared.should_end() {
            thread::sleep(TICK);
        }
    }
}

/// One session, from looking for the machine to the end.
fn session(target: &Target, tools: &Tools, limits: &Limits, settings: &Settings, shared: &Shared, input: &Receiver<Vec<u8>>, gap: bool) -> End {
    let found = match (target.tls, target.fingerprint) {
        (true, None) => return End::Never("no certificate accepted for this machine yet".into()),
        (true, Some(want)) => match discover::find(&target.addresses, want, limits) {
            Search::Found(a) => Some(a),
            Search::Nothing => None,
            Search::WrongCertificate { address, .. } => return End::NotOpened(format!("{address} shows a different certificate, password not sent")),
        },
        (false, _) => target.addresses.iter().find(|a| discover::port_open(a, port(false), limits.connect)).cloned(),
    };
    let Some(address) = found else { return End::NotOpened("AMT not found".into()) };
    let password = match crate::hosts::read_password(&target.pass_file) {
        Ok(p) => p,
        Err(e) => return End::Never(e),
    };
    if shared.should_end() {
        return End::Ours;
    }
    let login = Login { address: &address, user: CONSOLE_USER, password: &password, tls: target.tls };
    let mut s = match meshcmd::console(&tools.meshcmd, login, settings.cols.get(), settings.rows.get()) {
        Ok(s) => s,
        Err(Failed::Start(m)) => return End::Never(m),
        Err(Failed::TimeLimit(_)) => return End::NotOpened("no answer".into()),
    };

    // First the messages of `meshcmd`, until it says that the console is open.
    let limit = Instant::now() + settings.open;
    let mut head: Vec<u8> = vec![];
    let rest = loop {
        if shared.should_end() {
            return End::Ours;
        }
        if Instant::now() >= limit {
            return End::NotOpened("no answer".into());
        }
        match read(&mut s) {
            Got::Bytes(b) => head.extend(b),
            Got::Nothing => continue,
            Got::End => return End::NotOpened("AMT did not open it. Another program may use the console, AMT allows only one".into()),
        }
        if let Some(at) = head.windows(CONSOLE_STARTED.len()).position(|w| w == CONSOLE_STARTED.as_bytes()) {
            break head.split_off(at + CONSOLE_STARTED.len());
        }
    };
    // The password was read by now, so it does not have to stay on disk.
    s.secret = None;
    // Keys from before belong to the old session.
    while input.try_recv().is_ok() {}
    shared.heard.store(false, Ordering::Relaxed);
    if gap {
        shared.note(&format!("open again {} at {address}", clock()));
    }
    shared.set(State::Open { address, since: Instant::now() });
    // What is left of its own line is not text of the machine.
    let mut first = rest;
    let mut own_line = true;
    let mut last_words: Vec<u8> = vec![];
    let mut typed: Vec<u8> = vec![];
    let mut watch = Watch { pid: s.pid(), next: Instant::now(), since: None };
    loop {
        if shared.should_end() {
            return End::Ours;
        }
        if !first.is_empty() {
            let mut b = std::mem::take(&mut first);
            if own_line {
                let n = b.iter().take_while(|c| **c == b'\r' || **c == b'\n').count().min(2);
                own_line = n == b.len() && b.last() != Some(&b'\n');
                b.drain(..n);
            }
            // `meshcmd` says this at the end, and the machine did not print it.
            // It is shown only if more text follows.
            b.splice(..0, std::mem::take(&mut last_words));
            for bye in [&b"Disconnected\n"[..], b"Disconnected\r\n"] {
                if b.ends_with(bye) {
                    last_words = b.split_off(b.len() - bye.len());
                }
            }
            if !b.is_empty() {
                shared.heard.store(true, Ordering::Relaxed);
                shared.show(&b);
            }
        }
        while let Ok(b) = input.try_recv() {
            typed.extend(b);
        }
        if !typed.is_empty() {
            match s.terminal.write(&typed) {
                Ok(n) => drop(typed.drain(..n)),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => return End::Lost("meshcmd ended"),
            }
        }
        match read(&mut s) {
            Got::Bytes(b) => first = b,
            Got::Nothing => {}
            Got::End => return End::Lost("AMT closed it"),
        }
        if watch.dead(settings.silent, port(target.tls)) {
            return End::Lost("no sign of life");
        }
    }
}

/// Port for the console, with and without TLS.
fn port(tls: bool) -> u16 {
    if tls { 16995 } else { 16994 }
}

enum Got {
    Bytes(Vec<u8>),
    Nothing,
    End,
}

/// Wait a moment for output.
fn read(s: &mut Session) -> Got {
    let mut p = libc::pollfd { fd: s.terminal.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid entry. A signal or an error only means "look again".
    unsafe { libc::poll(&mut p, 1, TICK.as_millis() as i32) };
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
struct Watch {
    pid: u32,
    next: Instant,
    since: Option<Instant>,
}

impl Watch {
    fn dead(&mut self, limit: Duration, port: u16) -> bool {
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
        let waiting = ["tcp", "tcp6"].iter().any(|t| std::fs::read_to_string(format!("{proc}/net/{t}")).is_ok_and(|t| unconfirmed(&t, &sockets, port)));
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

    #[test]
    fn data_without_a_confirmation() {
        let t = "head\n 0: 0100007F:1234 C700A8C0:4263 01 00000008:00000000 01:00000014 00000003 1000 0 777 2 0\n 1: 0100007F:1235 C700A8C0:4263 01 00000000:00000000 00:00000000 00000000 1000 0 888 2 0\n";
        let s = |n: &str| vec![n.to_string()];
        assert!(unconfirmed(t, &s("777"), 16995));
        // Another port, all confirmed, not ours.
        assert!(!unconfirmed(t, &s("777"), 16994) && !unconfirmed(t, &s("888"), 16995) && !unconfirmed(t, &s("999"), 16995));
    }

    #[test]
    fn all_lines_in_order() {
        let out: String = (0..95).map(|i| format!("line {i}\r\n")).collect();
        let (c, _rx) = Console::fake(out.as_bytes());
        c.scroll(7);
        assert_eq!(c.text(), (0..95).map(|i| format!("line {i}")).collect::<Vec<_>>());
        assert_eq!(c.scrolled(), 7);
    }

    #[test]
    fn a_cleared_screen_is_kept() {
        let (c, _rx) = Console::fake(b"old 1\r\nold 2");
        c.shared.show(b"\r\nold 3\x1b[H\x1b[Jmenu\x1b[2J\x1b[Hnew");
        let t: Vec<String> = c.text().into_iter().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(t, ["old 1", "old 2", "old 3", "menu", "new"]);
        assert_eq!(c.screen().screen().contents(), "new");
    }

    /// Pseudo-random bytes with many escape sequences, while scrolling. The
    /// emulator must not panic, whatever the machine prints.
    #[test]
    fn hostile_output() {
        const PIECES: [&[u8]; 14] = [b"\x1b[", b"\x1b]", b"\x1b", b";", b"9999", b"0", b"r", b"H", b"J", b"?1049h", b"\n", b"\r", "宽".as_bytes(), b"L"];
        let (c, _rx) = Console::fake(b"");
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for i in 0..60_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let r = seed as usize;
            if r.is_multiple_of(3) { c.shared.show(&[(r >> 8) as u8]) } else { c.shared.show(PIECES[(r >> 8) % PIECES.len()]) }
            if i % 997 == 0 {
                c.scroll((r % 50) as isize - 25);
                c.shared.note("x");
            }
        }
        let _ = c.text();
    }
}
