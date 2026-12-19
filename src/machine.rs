//! One background worker for each machine in use.
//!
//! AMT needs seconds for an answer and is away now and then. The screens must
//! not wait for it. So a thread does the talking: it gets commands through one
//! channel and reports through another one. It also keeps the connection: when
//! AMT is away, it looks for it again by itself.
//!
//! Only one question is open at a time for each machine. AMT is a small
//! computer and gets unreliable with more.

use crate::amt::{self, BootDevice, Capabilities, Error, Event, Features, Link, Patience, Power, PowerAction, Step, Target, Tools};
use crate::audit;
use crate::discover::Limits;
use crate::inventory::Inventory;
use crate::media::{self, Image, Media};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::cell::RefCell;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Settings of a worker.
#[derive(Debug, Clone)]
pub struct Settings {
    pub limits: Limits,
    pub patience: Patience,
    /// Time between two looks at the power state. Zero: only when asked.
    pub refresh: Duration,
    /// A power change that waited longer than this is dropped. Who confirmed
    /// it looked at a state that is old by now.
    pub fresh: Duration,
    /// Wait before looking for a lost machine again: the first time, and the
    /// longest time. It doubles in between.
    pub retry: (Duration, Duration),
    pub media: media::Settings,
    /// Where the audit log is.
    pub audit_dir: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        let s = Duration::from_secs;
        Settings {
            limits: Limits::default(),
            patience: Patience::default(),
            refresh: s(15),
            // Longer than the slowest part takes while the machine is off.
            fresh: s(60),
            retry: (s(2), s(30)),
            media: media::Settings::default(),
            audit_dir: audit::state_dir(),
        }
    }
}

/// How it stands with a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Looking for it for the first time, or again after the user asked.
    Searching,
    Ready,
    /// A power change is running, with its present step.
    Busy(String),
    /// Away. This is normal for a while, and the worker keeps looking.
    Lost { since: Instant, tries: u32, why: String },
    /// Needs the user: wrong password, other certificate. Nothing is tried
    /// again until then.
    Stopped(Error),
}

/// What can happen to a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Happened {
    Connected,
    Failed(Error),
    Step(String),
    /// A power change ended, with any result.
    Ended,
    /// The user asks to look again.
    Again,
}

/// The state after something happened. It has no side effects, so every path
/// can be tested without a machine.
pub fn next_state(now: &State, what: Happened, at: Instant) -> State {
    match (now, what) {
        (_, Happened::Connected) => State::Ready,
        // Only these can get better without the user.
        (State::Lost { since, tries, .. }, Happened::Failed(e)) if is_away(&e) => State::Lost { since: *since, tries: tries + 1, why: e.to_string() },
        (_, Happened::Failed(e)) if is_away(&e) => State::Lost { since: at, tries: 1, why: e.to_string() },
        (_, Happened::Failed(e)) => State::Stopped(e),
        (_, Happened::Step(s)) => State::Busy(s),
        (State::Busy(_), Happened::Ended) => State::Ready,
        (s, Happened::Ended) => s.clone(),
        (State::Lost { .. } | State::Stopped(_), Happened::Again) => State::Searching,
        (s, Happened::Again) => s.clone(),
    }
}

/// Errors that go away by themselves with a machine that starts, restarts or
/// has a bad connection.
fn is_away(e: &Error) -> bool {
    matches!(e, Error::NotFound | Error::NoAnswer(_) | Error::Unexpected(_))
}

#[derive(Debug, Clone)]
pub enum Command {
    /// Read everything again.
    Read,
    Power { action: PowerAction, boot: BootDevice, asked: Instant },
    /// Turn the machine off, attach the image, and start from it.
    Image { image: Image, second: Option<PathBuf>, asked: Instant },
}

/// One thing the worker found out.
#[derive(Clone)]
pub enum News {
    State(State),
    Address(String),
    Power(Power),
    Version(Option<String>),
    Features(Features),
    Capabilities(Capabilities),
    Inventory(Box<Inventory>),
    Events(Vec<Event>),
    /// A part that could not be read. The rest is still good.
    Missing(&'static str, String),
    /// AMT took a power change. The machine is about to start or stop.
    Accepted,
    /// An image is being attached. It stays until someone detaches it.
    Media(Arc<Media>),
    /// The end of a power change.
    Result(Result<String, String>),
}

/// The side of the screens.
pub struct Handle {
    commands: Sender<Command>,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Handle {
    /// `false` if the worker is gone.
    pub fn send(&self, c: Command) -> bool {
        self.commands.send(c).is_ok()
    }

    /// Ask it to end. It finishes the question that is open, so that no
    /// password file is left behind and a power change is not cut in half.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn finished(&self) -> bool {
        self.thread.is_finished()
    }
}

/// Start the worker of a machine. `news` is called from its thread.
pub fn start(target: Target, tools: Tools, settings: Settings, news: impl Fn(News) + Send + 'static) -> Handle {
    let (commands, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = thread::spawn(move || {
        let state = RefCell::new(State::Searching);
        Worker { target: &target, tools: &tools, settings: &settings, news: &news, stop: &flag, commands: rx, state }.work();
    });
    Handle { commands, stop, thread }
}

struct Worker<'a> {
    target: &'a Target,
    tools: &'a Tools,
    settings: &'a Settings,
    news: &'a dyn Fn(News),
    stop: &'a AtomicBool,
    commands: Receiver<Command>,
    /// A cell, because the steps of a power change arrive while the worker
    /// itself is in use.
    state: RefCell<State>,
}

/// Name of the job in messages.
const BOOT: &str = "Start from an image";

/// Longest sleep in one piece, so that the end of the program does not wait.
const TICK: Duration = Duration::from_millis(100);

impl Worker<'_> {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn happened(&self, what: Happened) {
        let s = next_state(&self.state.borrow(), what, Instant::now());
        self.state.replace(s.clone());
        (self.news)(News::State(s));
    }

    /// Wait for a command. `None` when the time is over or the program ends.
    fn wait(&self, time: Option<Duration>) -> Option<Command> {
        let end = time.map(|t| Instant::now() + t);
        while !self.stopped() {
            match self.commands.recv_timeout(TICK) {
                Ok(c) => return Some(c),
                Err(RecvTimeoutError::Timeout) if end.is_some_and(|e| Instant::now() >= e) => return None,
                Err(RecvTimeoutError::Timeout) => {}
                // The screens are gone.
                Err(RecvTimeoutError::Disconnected) => {
                    self.stop.store(true, Ordering::Relaxed);
                }
            }
        }
        None
    }

    /// Find the machine and stay with it, until the program ends.
    fn work(&self) {
        let (first, longest) = self.settings.retry;
        let mut pause = first;
        (self.news)(News::State(State::Searching));
        while !self.stopped() {
            let failed = match amt::connect(self.target, self.tools, &self.settings.limits) {
                Ok(link) => {
                    pause = first;
                    (self.news)(News::Address(link.address().to_string()));
                    self.happened(Happened::Connected);
                    let Some(e) = self.stay(link) else { return };
                    e
                }
                Err(e) => e,
            };
            let away = is_away(&failed);
            self.happened(Happened::Failed(failed));
            // Without a limit if the user has to do something first.
            match self.wait(away.then_some(pause)) {
                // Never do a power change later than it was asked for.
                Some(Command::Power { action, .. }) => self.refuse(action.label(), "AMT is away, nothing was sent"),
                Some(Command::Image { .. }) => self.refuse(BOOT, "AMT is away, nothing was sent"),
                Some(Command::Read) => {
                    pause = first;
                    self.happened(Happened::Again);
                }
                None => pause = (pause * 2).min(longest),
            }
        }
    }

    /// Work with a machine that was found. Gives the error that ended it, or
    /// `None` at the end of the program.
    fn stay(&self, mut link: Link) -> Option<Error> {
        let refresh = Some(self.settings.refresh).filter(|r| !r.is_zero());
        // What is still to be read, the most important first. It is done in
        // small steps, so that a command does not wait for all of it.
        let mut open = Part::ALL.to_vec();
        let mut power = None;
        let mut looked = Instant::now();
        loop {
            if self.stopped() {
                return None;
            }
            // While there is something to read, only look whether a command is
            // there. Otherwise wait for one.
            let command = if open.is_empty() { self.wait(refresh) } else { self.commands.try_recv().ok() };
            match command {
                Some(Command::Read) => open = Part::ALL.to_vec(),
                Some(Command::Power { action, asked, .. }) if asked.elapsed() > self.settings.fresh => {
                    self.refuse(action.label(), "it had to wait too long, nothing was sent");
                }
                Some(Command::Image { asked, .. }) if asked.elapsed() > self.settings.fresh => {
                    self.refuse(BOOT, "it had to wait too long, nothing was sent");
                }
                Some(Command::Image { image, second, .. }) => {
                    self.boot_image(&mut link, image, second);
                    (self.news)(News::Address(link.address().to_string()));
                    open = vec![Part::Power, Part::Capabilities, Part::Events];
                }
                Some(Command::Power { action, boot, .. }) => {
                    self.change_power(&mut link, action, boot);
                    (self.news)(News::Address(link.address().to_string()));
                    // What can be requested depends on the state.
                    open = vec![Part::Power, Part::Capabilities, Part::Events];
                }
                None if open.is_empty() && !self.stopped() => open.push(Part::Power),
                None => {}
            }
            if self.stopped() || open.is_empty() {
                continue;
            }
            // Reading everything takes a minute while the machine is off. The
            // power state must not get old meanwhile.
            if refresh.is_some_and(|r| looked.elapsed() >= r) && !open.contains(&Part::Power) {
                open.insert(0, Part::Power);
            }
            let part = open.remove(0);
            if part == Part::Power {
                looked = Instant::now();
            }
            match self.read(&link, part) {
                Ok(n) => {
                    if let News::Power(p) = &n {
                        // Someone pressed the button, or the system was shut
                        // down. What can be requested is different now.
                        if power.as_ref().is_some_and(|old| old != p) {
                            open.extend([Part::Capabilities, Part::Events].into_iter().filter(|x| !open.contains(x)).collect::<Vec<_>>());
                        }
                        power = Some(p.clone());
                    }
                    (self.news)(n);
                }
                // Without the power state there is no connection.
                Err(e) if part == Part::Power || !matches!(e, Error::Unexpected(_)) => return Some(e),
                Err(e) => (self.news)(News::Missing(part.name(), e.to_string())),
            }
        }
    }

    fn read(&self, link: &Link, part: Part) -> Result<News, Error> {
        Ok(match part {
            Part::Power => News::Power(link.power_state()?),
            Part::Capabilities => News::Capabilities(link.capabilities()?),
            Part::Version => News::Version(link.version()?),
            Part::Inventory => News::Inventory(Box::new(link.inventory()?)),
            Part::Features => News::Features(link.features()?),
            Part::Events => News::Events(link.event_log()?),
        })
    }

    fn refuse(&self, what: &str, why: &str) {
        (self.news)(News::Result(Err(format!("{what}: {why}"))));
    }

    /// Add a line to the audit log.
    fn record(&self, link: &Link, line: &str) -> Result<(), String> {
        match &self.settings.audit_dir {
            Some(d) => audit::record(d, &format!("{} ({})", self.target.name, link.address()), line),
            None => Err("no HOME for the audit log".into()),
        }
    }

    fn set_power(&self, link: &mut Link, a: PowerAction, boot: BootDevice) -> Result<String, Error> {
        let step = |s: Step| match s {
            Step::Note(t) => self.happened(Happened::Step(t)),
            Step::Accepted(t) => {
                self.happened(Happened::Step(t));
                (self.news)(News::Accepted);
            }
        };
        let r = link.set_power(a, boot, &self.settings.patience, &step, &|| !self.stopped());
        // It only says yes after it saw the new state. Show it now, or the
        // screen says "done" and the old state at the same time.
        if r.is_ok() {
            (self.news)(News::Power(a.goal()));
        }
        r
    }

    /// Start the machine from an image, with a record before and after it.
    fn boot_image(&self, link: &mut Link, image: Image, second: Option<PathBuf>) {
        let what = format!("{BOOT} {}", image.path.display());
        if let Err(e) = self.record(link, &format!("run {what}")) {
            return self.refuse(BOOT, &format!("nothing was sent, {e}"));
        }
        let result = self.boot_steps(link, image, second);
        let _ = self.record(link, &match &result {
            Ok(m) => format!("done {what}: {m}"),
            Err(m) => format!("FAILED {what}: {m}"),
        });
        self.happened(Happened::Ended);
        (self.news)(News::Result(result));
    }

    /// The order is what made it work on real hardware, every time:
    /// 1. Off first. Then AMT is on its own address and does not move to
    ///    another one while the machine starts, which would cut the session.
    /// 2. Attach the image, and leave this session alone from then on.
    /// 3. Power on, once from the virtual CD.
    fn boot_steps(&self, link: &mut Link, image: Image, second: Option<PathBuf>) -> Result<String, String> {
        let text = |e: Error| e.to_string();
        if link.power_state().map_err(text)? != Power::Off {
            self.set_power(link, PowerAction::Off, BootDevice::Normal).map_err(text)?;
        }
        let name = image.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        self.happened(Happened::Step(format!("attaching {name}")));
        let s = self.settings;
        let media = Arc::new(Media::attach(self.target.clone(), self.tools.clone(), s.limits, s.media, image, second));
        (self.news)(News::Media(media.clone()));
        let end = Instant::now() + s.media.open * 4;
        loop {
            let problem = match media.state() {
                media::State::Attached { .. } => break,
                media::State::Ended(why) => why,
                _ if self.stopped() => "stopped".into(),
                _ if Instant::now() >= end => "no answer from AMT".into(),
                _ => {
                    thread::sleep(TICK);
                    continue;
                }
            };
            media.detach();
            return Err(format!("the image could not be attached ({problem}). The machine is off."));
        }
        self.happened(Happened::Step(format!("{name} is attached")));
        match self.set_power(link, PowerAction::On, BootDevice::AttachedImage) {
            Ok(_) => Ok(format!("started from {name}")),
            Err(e @ (Error::Unknown(_) | Error::Unconfirmed(_))) => Err(format!("{e}. The image stays attached.")),
            Err(e) => {
                // It was not started, so nobody reads the image.
                media.detach();
                Err(format!("{e}. The machine is off, the image was detached."))
            }
        }
    }

    /// One power change, with a record before and after it.
    fn change_power(&self, link: &mut Link, a: PowerAction, boot: BootDevice) {
        let what = format!("{}, next start: {}", a.label(), boot.label());
        if let Err(e) = self.record(link, &format!("run {what}")) {
            return self.refuse(a.label(), &format!("nothing was sent, {e}"));
        }
        let mut result = self.set_power(link, a, boot).map_err(|e| e.to_string());
        if let Err(m) = &mut result
            && boot != BootDevice::Normal
        {
            // The device is set before the power request. AMT keeps it.
            *m += &format!(". The next start may still use: {}", boot.label());
        }
        let line = match &result {
            Ok(m) => format!("done {what}: {m}"),
            Err(m) => format!("FAILED {what}: {m}"),
        };
        let _ = self.record(link, &line);
        self.happened(Happened::Ended);
        (self.news)(News::Result(result));
    }
}

/// Parts that are read one by one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Power,
    Capabilities,
    Version,
    Inventory,
    Features,
    Events,
}

impl Part {
    const ALL: [Part; 6] = [Part::Power, Part::Capabilities, Part::Version, Part::Inventory, Part::Features, Part::Events];

    fn name(self) -> &'static str {
        match self {
            Part::Power => "power state",
            Part::Capabilities => "boot abilities",
            Part::Version => "version",
            Part::Inventory => "hardware",
            Part::Features => "features",
            Part::Events => "events",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states() {
        let t = Instant::now();
        let away = || Happened::Failed(Error::NotFound);
        let lost = next_state(&State::Ready, away(), t);
        assert!(matches!(&lost, State::Lost { since, tries: 1, .. } if *since == t));
        // The time it was lost stays, however often it is looked for.
        let later = t + Duration::from_secs(9);
        assert!(matches!(next_state(&lost, away(), later), State::Lost { since, tries: 2, .. } if since == t));
        assert_eq!(next_state(&lost, Happened::Connected, t), State::Ready);
        assert_eq!(next_state(&lost, Happened::Again, t), State::Searching);
        // These need the user.
        let stopped = next_state(&lost, Happened::Failed(Error::LoginRefused), t);
        assert_eq!(stopped, State::Stopped(Error::LoginRefused));
        assert_eq!(next_state(&stopped, Happened::Again, t), State::Searching);
        // A power change.
        let busy = next_state(&State::Ready, Happened::Step("x".into()), t);
        assert_eq!(busy, State::Busy("x".into()));
        assert_eq!(next_state(&busy, Happened::Ended, t), State::Ready);
        assert_eq!(next_state(&State::Ready, Happened::Again, t), State::Ready);
    }
}
