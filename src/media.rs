//! Starting a machine from an image file on this computer (IDE redirection).
//!
//! AMT shows the file to the machine as a CD. Every block the machine reads
//! comes over the network, slowly: about 400 KB/s was measured.
//!
//! What was learned on real hardware:
//! - The session must not be replaced while the machine starts. It also must
//!   not end while the system still reads: that probably hung a machine once,
//!   with AMT gone from the network as well.
//! - A system that starts its network restarts the port that AMT uses too. AMT
//!   is away for up to a minute then, and the session survives it, if nobody
//!   gives up. A new session would show up as a new CD drive, which is of no
//!   use to a system that runs from the old one. So patience is everything.
//! - An empty floppy drive makes Linux reset the virtual USB device again and
//!   again, which cuts off the CD too. So there is always a blank floppy.
//! - The image itself is never changed, and no system is treated specially.

use crate::amt::{Target, Tools};
use crate::discover::Limits;
use crate::proc::PrivateDir;
use crate::session::{self, Got, NotOpen, Watch, What};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Bytes per second that were measured, for an estimate.
const USUAL_SPEED: u64 = 380_000;

/// `meshcmd` can not serve a file of this size or more. It counts the sectors
/// with `size >> 11`, and JavaScript does that in signed 32 bit numbers: from
/// 2 GiB on the count is negative and every read is refused, from 4 GiB on it
/// is a wrong number. The machine then starts from its disk, without any error.
/// Seen with the 4 GB Ubuntu Server image and meshcmd 1.2.5.
const TOO_BIG: u64 = 1 << 31;

/// An image file that was looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// Full path: `meshcmd` is started in another folder.
    pub path: PathBuf,
    pub size: u64,
    /// Can machines with a classic BIOS start from it, and those with UEFI?
    pub bios: bool,
    pub uefi: bool,
}

impl Image {
    /// Time to read all of it. Most systems need only a part.
    pub fn full_read(&self) -> Duration {
        Duration::from_secs(self.size / USUAL_SPEED)
    }
}

/// Look at an image file. An image without a start record is not refused, the
/// user may know better.
pub fn check(path: &Path) -> Result<Image, String> {
    let fail = |e: std::io::Error| format!("{}: {e}", path.display());
    let full = std::fs::canonicalize(path).map_err(fail)?;
    let mut f = File::open(&full).map_err(fail)?;
    let m = f.metadata().map_err(fail)?;
    if !m.is_file() || m.len() == 0 {
        return Err(format!("{}: not an image file", path.display()));
    }
    if m.len() >= TOO_BIG {
        let gb = m.len() as f64 / 1e9;
        return Err(format!("{}: {gb:.1} GB is too big, meshcmd can only serve images under 2.1 GB. Use a network installer image.", path.display()));
    }
    let (bios, uefi) = boot_records(&mut f).unwrap_or_default();
    Ok(Image { path: full, size: m.len(), bios, uefi })
}

/// Read the list of start records of a CD image ("El Torito"). It gives for
/// which kind of firmware there is one: classic BIOS, UEFI.
/// https://en.wikipedia.org/wiki/ISO_9660#El_Torito
fn boot_records(f: &mut File) -> Option<(bool, bool)> {
    let mut block = |n: u64| -> Option<[u8; 2048]> {
        let mut b = [0u8; 2048];
        f.seek(SeekFrom::Start(n * 2048)).ok()?;
        f.read_exact(&mut b).ok()?;
        Some(b)
    };
    // Block 17 names the block that holds the list.
    let head = block(17)?;
    if &head[1..6] != b"CD001" || !head[7..].starts_with(b"EL TORITO SPECIFICATION") {
        return None;
    }
    let list = block(u32::from_le_bytes(head[0x47..0x4b].try_into().ok()?).into())?;
    let (mut bios, mut uefi) = (false, false);
    // Entries of 32 bytes. The first one says for which firmware the second
    // one is. After that come groups: a head (0x90, the last one 0x91) with the
    // firmware and the number of entries, then the entries. 0x88: can start.
    let mut note = |firmware: u8, can_start: bool| match firmware {
        _ if !can_start => {}
        0xef => uefi = true,
        0 => bios = true,
        _ => {}
    };
    let entry = |i: usize| list.get(i * 32..i * 32 + 32);
    note(entry(0)?[1], entry(1)?[0] == 0x88);
    let mut i = 2;
    while let Some(h) = entry(i).filter(|h| matches!(h[0], 0x90 | 0x91)) {
        let n = usize::from(u16::from_le_bytes([h[2], h[3]]));
        for k in 1..=n {
            note(h[1], entry(i + k).is_some_and(|e| e[0] == 0x88));
        }
        if h[0] == 0x91 {
            break;
        }
        i += n + 1;
    }
    Some((bios, uefi))
}

#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// Time for `meshcmd` to attach the image.
    pub open: Duration,
    /// A connection on which nothing was confirmed for this long is dead. Too
    /// short is much worse than too long here, see above.
    pub silent: Duration,
    /// Wait before attaching again after a loss.
    pub retry: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        let s = Duration::from_secs;
        Settings { open: s(15), silent: s(180), retry: s(2) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Attaching,
    Attached { address: String, since: Instant },
    /// Lost after it was attached. It is attached again by itself.
    Lost { since: Instant, why: String },
    /// Over: detached, or it can not work without the user.
    Ended(String),
}

/// How much was read so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// Place in the image of the last read. It jumps back and forth, so this is
    /// no percentage.
    pub place: u64,
    /// All bytes read, some of them more than once.
    pub total: u64,
    /// Bytes per second, over the last seconds.
    pub speed: u64,
    /// When something was read last.
    pub last: Option<Instant>,
}

struct Shared {
    state: Mutex<State>,
    progress: Mutex<Progress>,
    /// Why the connection was lost, each time.
    losses: Mutex<Vec<String>>,
    stop: AtomicBool,
}

/// An image that is attached to a machine until `detach`.
pub struct Media {
    pub image: Image,
    shared: Arc<Shared>,
    thread: JoinHandle<()>,
}

impl Media {
    /// Attach an image. `second` is for the virtual floppy, a blank one if
    /// `None`. The login must have been checked before.
    pub fn attach(target: Target, tools: Tools, limits: Limits, settings: Settings, image: Image, second: Option<PathBuf>) -> Media {
        let shared = Arc::new(Shared { state: Mutex::new(State::Attaching), progress: Mutex::default(), losses: Mutex::default(), stop: false.into() });
        let (s, cd) = (shared.clone(), image.path.clone());
        let thread = thread::spawn(move || {
            let why = serve(&target, &tools, &limits, &settings, &s, cd, second);
            s.set(State::Ended(why));
        });
        Media { image, shared, thread }
    }

    pub fn state(&self) -> State {
        lock(&self.shared.state).clone()
    }

    pub fn progress(&self) -> Progress {
        *lock(&self.shared.progress)
    }

    /// How often the connection was lost.
    pub fn losses(&self) -> usize {
        lock(&self.shared.losses).len()
    }

    pub fn last_loss(&self) -> String {
        lock(&self.shared.losses).last().cloned().unwrap_or_default()
    }

    /// Take the image away. Whoever calls this has made sure that the machine
    /// is off, or that the user wants it anyway.
    pub fn detach(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }

    pub fn finished(&self) -> bool {
        self.thread.is_finished()
    }
}

/// See `lock` in console.rs.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn set(&self, s: State) {
        *lock(&self.state) = s;
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// A floppy of 1.44 MB with nothing on it.
fn blank_floppy(dir: &PrivateDir) -> std::io::Result<PathBuf> {
    let path = dir.write("blank_floppy.img", b"")?;
    // A file with holes, so it takes no room.
    File::options().write(true).open(&path)?.set_len(1_474_560)?;
    Ok(path)
}

/// Keep the image attached. Gives the reason for the end.
fn serve(target: &Target, tools: &Tools, limits: &Limits, settings: &Settings, shared: &Shared, cd: PathBuf, second: Option<PathBuf>) -> String {
    let dir = match PrivateDir::new() {
        Ok(d) => d,
        Err(e) => return format!("private folder: {e}"),
    };
    let floppy = match second.map_or_else(|| blank_floppy(&dir).map_err(|e| e.to_string()), |p| check(&p).map(|i| i.path)) {
        Ok(f) => f,
        Err(e) => return format!("second drive: {e}"),
    };
    let what = What::Media { cd: cd.clone(), floppy };
    // Every second counts for a system that waits for its CD.
    let limits = Limits { settle: Duration::ZERO, ..*limits };
    while !shared.stopped() {
        match session::open(target, tools, &limits, &what, settings.open, &|| shared.stopped()) {
            Ok((mut s, address, rest)) => {
                shared.set(State::Attached { address, since: Instant::now() });
                let why = watch(&mut s, rest, target.tls, settings, shared, &cd);
                let Some(why) = why else { break };
                lock(&shared.losses).push(why.clone());
                shared.set(State::Lost { since: Instant::now(), why });
            }
            Err(NotOpen::Stopped) => break,
            Err(NotOpen::Never(m)) => return m,
            Err(NotOpen::Again(m)) => {
                let mut s = lock(&shared.state);
                // Keep the time of the loss.
                if let State::Lost { why, .. } = &mut *s {
                    *why = m;
                }
            }
        }
        let until = Instant::now() + settings.retry;
        while Instant::now() < until && !shared.stopped() {
            thread::sleep(Duration::from_millis(20));
        }
    }
    "detached".into()
}

/// Watch a session until it is lost, with the reason, or until we end it.
fn watch(s: &mut session::Session, rest: Vec<u8>, tls: bool, settings: &Settings, shared: &Shared, cd: &Path) -> Option<String> {
    let mut text = rest;
    let mut dead = Watch::new(s.pid(), tls);
    let mut meter = Meter::new(s.pid(), cd, lock(&shared.progress).total);
    loop {
        if shared.stopped() {
            return None;
        }
        match session::read(s, Duration::from_millis(100)) {
            Got::Bytes(b) => text.extend(b),
            Got::Nothing => {}
            Got::End => return Some("meshcmd ended".into()),
        }
        // It says so, but stays there and does nothing any more.
        if String::from_utf8_lossy(&text).contains("Disconnected") {
            return Some("AMT closed the connection".into());
        }
        // A new read is a question that came from the machine.
        if meter.look(&shared.progress) {
            dead.alive();
        }
        if dead.dead(settings.silent) {
            return Some("no sign of life".into());
        }
    }
}

/// Finds out how much was read. `meshcmd` does not say it, but Linux knows the
/// place in the open file and counts the bytes of the process.
struct Meter {
    pid: u32,
    cd: PathBuf,
    /// Read in earlier sessions.
    before: u64,
    /// Bytes of the process that were not the image.
    start: Option<u64>,
    next: Instant,
    /// Times and totals of the last seconds.
    seen: Vec<(Instant, u64)>,
}

impl Meter {
    fn new(pid: u32, cd: &Path, before: u64) -> Meter {
        Meter { pid, cd: cd.into(), before, start: None, next: Instant::now(), seen: vec![] }
    }

    /// `true` if the machine read something since the last look.
    fn look(&mut self, out: &Mutex<Progress>) -> bool {
        let now = Instant::now();
        if now < self.next {
            return false;
        }
        self.next = now + Duration::from_secs(1);
        let (Some(read), Some(place)) = (self.bytes(), self.place()) else { return false };
        let total = self.before + read - *self.start.get_or_insert(read);
        self.seen.push((now, total));
        self.seen.retain(|(t, _)| now.duration_since(*t) <= Duration::from_secs(8));
        let (t0, b0) = self.seen[0];
        let mut p = lock(out);
        // Its own small reads, such as for the keep-alive, do not count.
        let more = total > p.total + 1024;
        if more {
            p.last = Some(now);
        }
        *p = Progress { place, total, speed: ((total - b0) as f64 / now.duration_since(t0).as_secs_f64().max(1.0)) as u64, last: p.last };
        more
    }

    fn bytes(&self) -> Option<u64> {
        let io = std::fs::read_to_string(format!("/proc/{}/io", self.pid)).ok()?;
        io.lines().find_map(|l| l.strip_prefix("rchar: "))?.parse().ok()
    }

    fn place(&self) -> Option<u64> {
        let proc = format!("/proc/{}", self.pid);
        let fd = std::fs::read_dir(format!("{proc}/fd")).ok()?.flatten().find(|f| std::fs::read_link(f.path()).is_ok_and(|p| p == self.cd))?;
        let info = std::fs::read_to_string(format!("{proc}/fdinfo/{}", fd.file_name().to_str()?)).ok()?;
        info.lines().find_map(|l| l.strip_prefix("pos:"))?.trim().parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CD image with nothing but start records.
    fn image(dir: &PrivateDir, name: &str, first: u8, more: &[(u8, u8)]) -> PathBuf {
        let mut b = vec![0u8; 20 * 2048];
        b[17 * 2048 + 1..17 * 2048 + 6].copy_from_slice(b"CD001");
        b[17 * 2048 + 7..17 * 2048 + 30].copy_from_slice(b"EL TORITO SPECIFICATION");
        b[17 * 2048 + 0x47] = 19;
        let list = &mut b[19 * 2048..];
        (list[0], list[1], list[32]) = (1, first, 0x88);
        for (i, (firmware, ok)) in more.iter().enumerate() {
            let at = 64 + i * 64;
            (list[at], list[at + 1], list[at + 2], list[at + 32]) = (if i + 1 == more.len() { 0x91 } else { 0x90 }, *firmware, 1, *ok);
        }
        dir.write(name, &b).unwrap()
    }

    #[test]
    fn which_firmware_can_start_it() {
        let d = PrivateDir::new().unwrap();
        let what = |p: PathBuf| check(&p).map(|i| (i.bios, i.uefi)).unwrap();
        assert_eq!(what(image(&d, "both", 0, &[(0xef, 0x88)])), (true, true));
        assert_eq!(what(image(&d, "bios", 0, &[(0xef, 0x00)])), (true, false));
        assert_eq!(what(image(&d, "uefi", 0xef, &[])), (false, true));
        assert_eq!(what(image(&d, "more", 0, &[(1, 0x88), (0xef, 0x88)])), (true, true));
        // Not a CD image, but maybe a disk image: allowed.
        assert_eq!(what(d.write("raw", &[7; 5000]).unwrap()), (false, false));
        assert!(check(d.path()).is_err() && check(Path::new("/no/such/file")).is_err());
        assert!(check(&d.write("empty", b"").unwrap()).is_err());
    }

    #[test]
    fn images_that_meshcmd_can_not_serve_are_refused() {
        let d = PrivateDir::new().unwrap();
        let p = d.write("big", b"x").unwrap();
        // A file with a hole: takes no room on the disk.
        let f = File::options().write(true).open(&p).unwrap();
        f.set_len(TOO_BIG - 2048).unwrap();
        assert!(check(&p).is_ok());
        for size in [TOO_BIG, 4_079_484_928, 5_000_000_000] {
            f.set_len(size).unwrap();
            assert!(check(&p).unwrap_err().contains("too big"));
        }
    }

    #[test]
    fn blank_floppy_has_the_right_size() {
        let d = PrivateDir::new().unwrap();
        assert_eq!(std::fs::metadata(blank_floppy(&d).unwrap()).unwrap().len(), 1_474_560);
    }
}
