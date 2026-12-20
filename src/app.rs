//! State of the screens, and what keys and clicks do. Nothing is drawn here,
//! see `ui.rs`.
//!
//! The screens never wait for a machine: each machine in use has a worker
//! (`machine.rs`), and other slow jobs run in threads. All of them report with
//! a `Msg`.

use crate::canvas::{Kind, Rect};
use crate::keys;
use std::path::Path;
use std::sync::Arc;
use tetron_amttui::media::{self, Image, Media};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use tetron_amttui::amt::{BootDevice, Capabilities, Event, Features, Power, PowerAction, Target, Tools};
use tetron_amttui::console::{self, Console};
use tetron_amttui::discover::{self, Fingerprint, Found};
use tetron_amttui::inventory::{self, Inventory};
use tetron_amttui::machine::{self, Command, Handle, News, Settings, State};
use tetron_amttui::output::{self, Change};
use tetron_amttui::web::{self, Spot, Web};
use tetron_amttui::{audit, hosts};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Machines,
    Info,
    Console,
    Media,
    Events,
}

pub const NAV: [Screen; 5] = [Screen::Machines, Screen::Info, Screen::Console, Screen::Media, Screen::Events];

impl Screen {
    pub fn title(self) -> &'static str {
        match self {
            Screen::Machines => "Machines",
            Screen::Info => "Info",
            Screen::Console => "Console",
            Screen::Media => "Media",
            Screen::Events => "Events",
        }
    }
}

/// What a thread reports.
pub enum Msg {
    /// From a worker. The number tells which run of which machine.
    News(u64, News),
    /// What was found at the addresses of a machine that is being added or
    /// checked.
    Identified(Box<Draft>, Option<Found>),
    Scanned(String, Result<Vec<Found>, String>),
}

/// A machine of the list with everything known about it.
pub struct Machine {
    pub target: Target,
    /// Number of the present worker. News of an older one is ignored.
    run: u64,
    handle: Option<Handle>,
    /// `None`: not contacted yet.
    pub state: Option<State>,
    pub address: Option<String>,
    pub power: Option<(Power, Instant)>,
    pub version: Option<String>,
    pub features: Option<Features>,
    pub capabilities: Option<Capabilities>,
    pub inventory: Option<Inventory>,
    pub events: Option<Vec<Event>>,
    pub missing: Vec<(&'static str, String)>,
    /// The text console, while the user has it open.
    pub console: Option<Console>,
    /// The image that was chosen, and the file for the second drive.
    pub image: Option<Image>,
    pub second: Option<PathBuf>,
    /// The image that is attached.
    pub media: Option<Arc<Media>>,
    /// A start from the image is running.
    pub booting: bool,
    /// What happened while starting from the image, with the time of day.
    pub steps: Vec<(String, String)>,
    /// Result of the last power change.
    pub last: Option<(Result<String, String>, Instant)>,
}

impl Machine {
    fn new(target: Target) -> Machine {
        Machine {
            target,
            run: 0,
            handle: None,
            state: None,
            address: None,
            power: None,
            version: None,
            features: None,
            capabilities: None,
            inventory: None,
            events: None,
            missing: vec![],
            console: None,
            image: None,
            second: None,
            media: None,
            booting: false,
            steps: vec![],
            last: None,
        }
    }

    /// Address of the operating system, as far as this computer knows it.
    pub fn os_address(&self) -> Option<String> {
        let table = std::fs::read_to_string("/proc/net/arp").ok()?;
        inventory::os_address(&table, &self.inventory.as_ref()?.mac, self.address.as_deref()?)
    }

    /// Can this be requested now? Machines that do not say what they support
    /// are believed to support it. They can still refuse.
    pub fn offers(&self, a: PowerAction) -> bool {
        // While a console is open, AMT takes "off" and "cycle" from its list
        // and leaves "reset". We close the console before these two, so they
        // are possible whenever a reset is.
        let closes = matches!(a, PowerAction::Off | PowerAction::Cycle);
        let has = |list: &[u8], a: PowerAction| list.contains(&a.number());
        self.capabilities.as_ref().is_none_or(|c| c.power.is_empty() || has(&c.power, a) || closes && has(&c.power, PowerAction::Reset))
    }

    pub fn can_boot(&self, b: BootDevice) -> bool {
        let (Some(c), Some(need)) = (&self.capabilities, b.needs()) else { return true };
        c.boot.is_empty() || c.boot.iter().any(|x| x == need)
    }
}

/// A machine that is being added or changed, before it is saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub target: Target,
    /// Its name in the list, if it is there already.
    pub old: Option<String>,
    /// Typed password, saved to a file of its own at the end.
    password: Secret,
}

impl Draft {
    /// A machine of the list, unchanged.
    pub fn of(t: &Target) -> Draft {
        Draft { target: t.clone(), old: Some(t.name.clone()), password: Secret::default() }
    }
}

/// A typed password. It never shows up in debug output.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "(hidden)")
    }
}

pub const FIELDS: [&str; 5] = ["Name", "Address", "User", "Password file", "or password"];
/// Field that is shown as stars.
pub const F_PASSWORD: usize = 4;

#[derive(Debug, Clone, Default)]
pub struct Form {
    pub text: [Secret; 5],
    pub at: usize,
    pub error: String,
    /// The machine that is being changed.
    pub old: Option<Target>,
}

/// What a yes in a dialog does.
#[derive(Debug, Clone)]
pub enum Do {
    Power(PowerAction, BootDevice),
    Save(Draft),
    Remove(String),
    Image,
    Detach,
    Quit,
}

/// What is on top of the screen.
#[derive(Debug, Clone)]
pub enum Mode {
    Normal,
    /// The first line that is visible.
    Help(usize),
    Message(String, Vec<String>),
    /// A question. `y` or a click says yes, Enter does not.
    Ask { title: String, text: Vec<(String, Kind)>, yes: &'static str, then: Do },
    /// Row of the cursor, and the boot device that is chosen.
    Power { at: usize, boot: BootDevice },
    Form(Form),
    /// The network that is typed.
    Scan(String),
    Found { network: String, list: Vec<Found>, at: usize },
    /// Choosing a file. `second`: for the second drive.
    Files { dir: PathBuf, list: Vec<(String, bool)>, at: usize, second: bool },
    /// Where the page of MeshCommander shall be reachable.
    WebWhere { list: Vec<Spot>, at: usize },
    /// It runs: its address, and how to open it.
    WebOn,
    /// Switching on a graphics output over SSH: the login that is typed, and
    /// the row of the choice.
    Output { target: String, at: usize },
    /// A thread is at work. Esc stops waiting for it.
    Wait(String),
}

/// What a click on a region does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Key(KeyCode),
    Nav(usize),
    Row(usize),
    Tab(usize),
    /// A row in the power menu, the form or the scan list.
    Item(usize),
    InputOff,
    /// Inside a dialog, but on nothing.
    Nothing,
    /// End the program, after a question if an image is in use.
    Quit,
    /// Open the help, also while a filter or the console takes the keys.
    Help,
    /// Ask for a network to scan, from any screen.
    Scan,
}

/// Everything the program was started with.
pub struct Options {
    pub list: PathBuf,
    pub tools: Tools,
    pub settings: Settings,
    /// Idle time after which changes are locked again. `None`: never.
    pub relock: Option<Duration>,
    pub export_dir: Option<PathBuf>,
    pub console: console::Settings,
    /// The command key of the console, as the byte of Ctrl with a letter.
    pub prefix: u8,
    /// Where the page of MeshCommander is offered first.
    pub web: web::Wish,
    pub web_port: u16,
}

/// Ctrl-]
pub const DEFAULT_PREFIX: u8 = 0x1d;

pub struct App {
    pub machines: Vec<Machine>,
    /// The machine that Info, Events and the power menu are about.
    pub current: Option<usize>,
    pub screen: Screen,
    pub mode: Mode,
    /// Is the navigation pane in use?
    pub nav: bool,
    pub nav_at: usize,
    /// Row of the cursor in Machines and in Events.
    pub at: usize,
    pub scroll: usize,
    /// Rows the main pane can show. Set by `ui`.
    pub rows: usize,
    pub details: bool,
    pub filter: String,
    pub filtering: bool,
    pub status: (String, Kind),
    /// Keys go to the machine, while the Console screen is open.
    pub input: bool,
    /// The command key was pressed: the next key is for us.
    pub command: bool,
    /// The console fills the whole terminal.
    pub zoom: bool,
    pub unlocked: bool,
    touched: Instant,
    pub quit: bool,
    /// Regions that can be clicked. Set by `ui`, the last match counts.
    pub hits: Vec<(Rect, Hit)>,
    pub options: Options,
    tx: Sender<Msg>,
    runs: u64,
    /// Workers that were told to end.
    closing: Vec<Handle>,
    closing_consoles: Vec<Console>,
    closing_media: Vec<Arc<Media>>,
    /// Where the last file was chosen.
    pub last_dir: PathBuf,
    /// MeshCommander, for all machines.
    pub web: Option<Web>,
    /// A program that shall have the terminal now. The main loop runs it.
    pub foreground: Option<Foreground>,
    /// The SSH login that was used last, for each machine.
    logins: Vec<(String, String)>,
}

/// A program that needs the whole terminal for a while.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Foreground {
    /// tetron-ladybird with this address.
    Browser(String),
    /// The output of a machine, over SSH.
    Output { name: String, target: String, what: Change },
}

impl App {
    pub fn new(list: Vec<Target>, options: Options, tx: Sender<Msg>) -> App {
        App {
            machines: list.into_iter().map(Machine::new).collect(),
            current: None,
            screen: Screen::Machines,
            mode: Mode::Normal,
            nav: false,
            nav_at: 0,
            at: 0,
            scroll: 0,
            rows: 1,
            details: false,
            filter: String::new(),
            filtering: false,
            status: (String::new(), Kind::Normal),
            input: false,
            command: false,
            zoom: false,
            unlocked: false,
            touched: Instant::now(),
            quit: false,
            hits: vec![],
            options,
            tx,
            runs: 0,
            closing: vec![],
            closing_consoles: vec![],
            closing_media: vec![],
            last_dir: std::env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from),
            web: None,
            foreground: None,
            logins: vec![],
        }
    }

    pub fn machine(&self) -> Option<&Machine> {
        self.machines.get(self.current?)
    }

    fn say(&mut self, kind: Kind, text: impl Into<String>) {
        self.status = (text.into(), kind);
    }

    // ----- time ---------------------------------------------------------------

    /// Lock again after a time without input.
    pub fn tick(&mut self, now: Instant) {
        if self.unlocked && self.options.relock.is_some_and(|r| now.duration_since(self.touched) >= r) {
            self.unlocked = false;
            self.input = false;
            // A question that was left open must not be answered later.
            if matches!(self.mode, Mode::Ask { then: Do::Power(..), .. } | Mode::Power { .. }) {
                self.mode = Mode::Normal;
            }
            self.say(Kind::Normal, "locked again after idle time");
        }
        self.closing.retain(|h| !h.finished());
        self.closing_consoles.retain(|c| !c.finished());
        self.closing_media.retain(|m| !m.finished());
        if self.web.as_mut().is_some_and(|w| !w.alive()) {
            self.web = None;
            self.say(Kind::Bad, "MeshCommander has ended by itself");
        }
        for m in &mut self.machines {
            if let Some(x) = m.media.take_if(|x| x.finished()) {
                let why = if let media::State::Ended(w) = x.state() { w } else { String::new() };
                m.steps.push((console::clock(), format!("image: {why}")));
            }
        }
    }

    /// Tell all workers to end. The main loop waits for `workers_left`.
    pub fn stop_all(&mut self) {
        self.web = None;
        for m in &mut self.machines {
            self.closing.extend(m.handle.take());
            self.closing_consoles.extend(m.console.take());
            self.closing_media.extend(m.media.take());
        }
        self.closing_media.iter().for_each(|m| m.detach());
        self.closing_consoles.iter().for_each(Console::stop);
        self.closing.iter().for_each(Handle::stop);
    }

    pub fn workers_left(&mut self) -> usize {
        self.closing.retain(|h| !h.finished());
        self.closing_consoles.retain(|c| !c.finished());
        self.closing_media.retain(|m| !m.finished());
        self.closing.len() + self.closing_consoles.len() + self.closing_media.len()
    }

    // ----- messages -----------------------------------------------------------

    pub fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::News(run, news) => self.on_news(run, news),
            Msg::Identified(draft, found) if matches!(self.mode, Mode::Wait(_)) => self.ask_certificate(*draft, found),
            Msg::Scanned(network, result) if matches!(self.mode, Mode::Wait(_)) => {
                self.mode = match result {
                    Ok(list) if list.is_empty() => Mode::Message("SCAN".into(), vec![format!("No AMT found in {network}.")]),
                    Ok(list) => Mode::Found { network, list, at: 0 },
                    Err(e) => Mode::Message("SCAN".into(), vec![e]),
                }
            }
            // The user stopped waiting.
            Msg::Identified(..) | Msg::Scanned(..) => {}
        }
    }

    fn on_news(&mut self, run: u64, news: News) {
        let Some(i) = self.machines.iter().position(|m| m.run == run && m.handle.is_some()) else { return };
        let m = &mut self.machines[i];
        match news {
            News::Media(x) => m.media = Some(x),
            News::State(s) => {
                // The steps of a start from an image are kept on its screen.
                if let State::Busy(step) = &s
                    && m.booting
                {
                    m.steps.push((console::clock(), step.clone()));
                }
                // A login that is refused now would be refused there too, again
                // and again.
                if matches!(s, State::Stopped(_))
                    && let Some(c) = m.console.take()
                {
                    c.stop();
                    self.closing_consoles.push(c);
                }
                m.state = Some(s);
            }
            // Open the console again at once: the first text comes soon.
            News::Accepted => m.console.iter().for_each(|c| c.pause(false)),
            News::Address(a) => m.address = Some(a),
            News::Power(p) => {
                // What can be requested belongs to the state before. It is read
                // again some seconds later. Until then nothing is held back: a
                // machine that is off now must be offered "on" at once.
                if m.power.as_ref().is_some_and(|(old, _)| *old != p)
                    && let Some(c) = &mut m.capabilities
                {
                    c.power.clear();
                }
                m.power = Some((p, Instant::now()));
            }
            News::Version(v) => m.version = v,
            News::Features(f) => m.features = Some(f),
            News::Capabilities(c) => m.capabilities = Some(c),
            News::Inventory(x) => m.inventory = Some(*x),
            News::Events(e) => m.events = Some(e),
            News::Missing(what, why) => {
                m.missing.retain(|(w, _)| *w != what);
                m.missing.push((what, why));
            }
            News::Result(r) => {
                if std::mem::take(&mut m.booting) {
                    m.steps.push((console::clock(), r.clone().unwrap_or_else(|e| format!("FAILED: {e}"))));
                }
                let (kind, text) = match &r {
                    Ok(t) => (Kind::Good, t.clone()),
                    Err(t) => (Kind::Bad, t.clone()),
                };
                let text = format!("{}: {text}", m.target.name);
                m.last = Some((r, Instant::now()));
                m.console.iter().for_each(|c| c.pause(false));
                self.say(kind, text);
            }
        }
    }

    // ----- machines -----------------------------------------------------------

    fn start(&mut self, i: usize) {
        self.close_console(i);
        self.runs += 1;
        let (run, tx) = (self.runs, self.tx.clone());
        let m = &mut self.machines[i];
        if let Some(h) = m.handle.take() {
            h.stop();
            self.closing.push(h);
        }
        // An attached image must survive this: the machine may read it.
        let keep = (m.image.take(), m.second.take(), m.media.take(), std::mem::take(&mut m.steps));
        *m = Machine { run, state: Some(State::Searching), ..Machine::new(m.target.clone()) };
        (m.image, m.second, m.media, m.steps) = keep;
        let news = move |n| drop(tx.send(Msg::News(run, n)));
        m.handle = Some(machine::start(m.target.clone(), self.options.tools.clone(), self.options.settings.clone(), news));
    }

    // ----- boot media ---------------------------------------------------------

    /// Open the file chooser in this folder.
    fn browse(&mut self, dir: PathBuf, second: bool) {
        let mut list: Vec<(String, bool)> = match std::fs::read_dir(&dir) {
            Ok(d) => d
                .flatten()
                .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path().is_dir())))
                .filter(|(n, is_dir)| !n.starts_with('.') && (*is_dir || [".iso", ".img", ".ima", ".flp"].iter().any(|x| n.to_lowercase().ends_with(x))))
                .collect(),
            Err(e) => return self.say(Kind::Bad, format!("{}: {e}", dir.display())),
        };
        // Folders first, then by name.
        list.sort_by_key(|(n, is_dir)| (!is_dir, n.to_lowercase()));
        list.insert(0, ("..".into(), true));
        self.mode = Mode::Files { dir, list, at: 0, second };
    }

    fn key_files(&mut self, code: KeyCode, dir: PathBuf, list: Vec<(String, bool)>, at: usize, second: bool) {
        let page = 10;
        let last = list.len() - 1;
        let at = match code {
            KeyCode::Esc => return,
            KeyCode::Backspace | KeyCode::Left => return self.browse(dir.parent().unwrap_or(&dir).to_path_buf(), second),
            KeyCode::Enter => {
                return match &list[at] {
                    (n, _) if n == ".." => self.browse(dir.parent().unwrap_or(&dir).to_path_buf(), second),
                    (n, true) => self.browse(dir.join(n), second),
                    (n, false) => self.choose(&dir.join(n), second),
                };
            }
            KeyCode::Up => at.saturating_sub(1),
            KeyCode::Down => (at + 1).min(last),
            KeyCode::PageUp => at.saturating_sub(page),
            KeyCode::PageDown => (at + page).min(last),
            // To the next name with this first letter.
            KeyCode::Char(c) => (1..=list.len()).map(|i| (at + i) % list.len()).find(|i| list[*i].0.to_lowercase().starts_with(c.to_ascii_lowercase())).unwrap_or(at),
            _ => at,
        };
        self.mode = Mode::Files { dir, list, at, second };
    }

    /// Take a file for the CD or for the second drive.
    fn choose(&mut self, path: &Path, second: bool) {
        let Some(i) = self.current else { return };
        match media::check(path) {
            Ok(image) => {
                self.last_dir = image.path.parent().unwrap_or(Path::new("/")).to_path_buf();
                self.mode = Mode::Normal;
                if second { self.machines[i].second = Some(image.path) } else { self.machines[i].image = Some(image) }
            }
            Err(e) => self.say(Kind::Bad, e),
        }
    }

    /// Ask before a start from the image.
    fn ask_image(&mut self) {
        let Some(m) = self.machine() else { return };
        let Some(image) = &m.image else { return self.browse(self.last_dir.clone(), false) };
        if m.media.is_some() {
            return self.say(Kind::Warn, "an image is attached already. Detach it first (x)");
        }
        if !matches!(m.state, Some(State::Ready)) {
            return self.say(Kind::Warn, "the machine is not ready, nothing was sent");
        }
        if !m.can_boot(BootDevice::AttachedImage) || m.features.as_ref().is_some_and(|f| f.ider == Some(false)) {
            return self.say(Kind::Warn, "boot media (IDE-R) is not supported, or turned off in AMT");
        }
        if !self.unlocked {
            return self.say(Kind::Warn, "locked: press u to unlock changes");
        }
        let name = &m.target.name;
        let file = image.path.file_name().unwrap_or_default().to_string_lossy();
        let mut text = vec![(format!("Start {name} ({}) from {file}?", m.address.as_deref().unwrap_or("?")), Kind::Head)];
        if !matches!(m.power, Some((Power::Off, _))) {
            text.push((format!("{name} is not off. It will be powered off hard, the running system is not shut down cleanly."), Kind::Warn));
        }
        if !image.bios && !image.uefi {
            text.push(("No start record was found in this file. The machine may not be able to start from it.".into(), Kind::Warn));
        }
        text.push(("The image stays attached until you detach it. Most installers read it to the end, so keep this program running.".into(), Kind::Normal));
        self.mode = Mode::Ask { title: format!("CONFIRM: {name}"), text, yes: "[ Run (y) ]", then: Do::Image };
    }

    /// Detach at once if the machine is off, and ask otherwise.
    fn ask_detach(&mut self) {
        let Some(m) = self.machine().filter(|m| m.media.is_some()) else { return };
        if matches!(m.power, Some((Power::Off, _))) && matches!(m.state, Some(State::Ready)) {
            return self.yes(Do::Detach);
        }
        let text = vec![
            (format!("Detach the image from {}?", m.target.name), Kind::Head),
            ("The machine is not known to be off and may still read it. Without it, the system can hang, and then AMT may not be reachable until someone is at the machine.".into(), Kind::Warn),
        ];
        self.mode = Mode::Ask { title: "DETACH".into(), text, yes: "[ Detach anyway (y) ]", then: Do::Detach };
    }

    /// Keys of the Media screen. `false` leaves a key to the other screens.
    fn key_media(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Enter => self.ask_image(),
            KeyCode::Char('f') => self.browse(self.last_dir.clone(), false),
            KeyCode::Char('n') => self.browse(self.last_dir.clone(), true),
            KeyCode::Char('x') => self.ask_detach(),
            _ => return false,
        }
        true
    }

    /// End the program. An image that is in use needs a yes first.
    fn ask_quit(&mut self) {
        let used: Vec<&str> = self.machines.iter().filter(|m| m.media.is_some() && !matches!(m.power, Some((Power::Off, _)))).map(|m| m.target.name.as_str()).collect();
        if used.is_empty() {
            self.quit = true;
            return;
        }
        let text = vec![
            (format!("An image is attached to {}.", used.join(", ")), Kind::Head),
            ("Quitting detaches it. A system that still reads it can hang.".into(), Kind::Warn),
        ];
        self.mode = Mode::Ask { title: "QUIT".into(), text, yes: "[ Quit anyway (y) ]", then: Do::Quit };
    }

    // ----- the screen of a machine in a browser -------------------------------

    /// Show the address of MeshCommander, or ask where it shall be reachable.
    fn open_web(&mut self) {
        let Some(m) = self.machine() else { return self.say(Kind::Warn, "choose a machine first (Enter)") };
        // The worker has compared the certificate by then. The page does not.
        let Some(address) = m.address.clone().filter(|_| !matches!(m.state, Some(State::Stopped(_)))) else {
            return self.say(Kind::Warn, "the machine was not reached yet, try again when its state is shown");
        };
        if self.web.is_some() {
            return self.mode = Mode::WebOn;
        }
        let list = web::spots(&address);
        if list.is_empty() {
            return self.say(Kind::Bad, "this computer has no address that the page could be reached at");
        }
        let last = self.options.settings.audit_dir.as_deref().and_then(web::remembered);
        match self.options.web.row(&list, last.as_ref()) {
            Ok(at) => self.mode = Mode::WebWhere { list, at },
            Err(e) => self.say(Kind::Bad, e),
        }
    }

    fn start_web(&mut self, spot: Spot) {
        let place = spot.place.clone();
        match Web::start(&self.options.tools.meshcmd, spot, self.options.web_port) {
            Ok(w) => {
                self.record("-", &format!("MeshCommander started at {}", w.at()));
                self.web = Some(w);
                self.mode = Mode::WebOn;
                // Only for comfort, so a failure is no reason to stop.
                if let Some(d) = &self.options.settings.audit_dir {
                    let _ = web::remember(d, &place);
                }
            }
            Err(e) => self.say(Kind::Bad, e),
        }
    }

    /// The address of the page for the chosen machine.
    pub fn web_url(&self) -> Option<String> {
        let (w, m) = (self.web.as_ref()?, self.machine()?);
        Some(web::url(w.at(), m.address.as_deref()?, &m.target.user, m.target.tls))
    }

    fn key_web(&mut self, code: KeyCode) {
        let Some(url) = self.web_url() else { return };
        let graphical = has_desktop();
        let code = match code {
            KeyCode::Enter => KeyCode::Char(if graphical { 'g' } else { 'l' }),
            c => c,
        };
        self.mode = Mode::WebOn;
        match code {
            KeyCode::Esc | KeyCode::Char('w' | 'q') => self.mode = Mode::Normal,
            KeyCode::Char('x') => {
                (self.web, self.mode) = (None, Mode::Normal);
                self.record("-", "MeshCommander ended");
                self.say(Kind::Good, "MeshCommander ended, its page is closed for everybody");
            }
            KeyCode::Char('l') if in_path(LADYBIRD) => self.foreground = Some(Foreground::Browser(url)),
            KeyCode::Char('n') => self.ask_output(),
            KeyCode::Char('l') => self.say(Kind::Warn, "tetron-ladybird is not installed. Open the address in another browser"),
            KeyCode::Char('g') if graphical => {
                let quiet = std::process::Stdio::null;
                match std::process::Command::new("xdg-open").arg(url).stdin(quiet()).stdout(quiet()).stderr(quiet()).spawn() {
                    Ok(mut c) => {
                        // Its end has to be noted, or it stays as a zombie.
                        std::thread::spawn(move || c.wait());
                        self.say(Kind::Good, "opened in the browser");
                    }
                    Err(e) => self.say(Kind::Bad, format!("xdg-open: {e}. Open the address by hand")),
                }
            }
            KeyCode::Char('g') => self.say(Kind::Warn, "no desktop here. Open the address on another computer"),
            _ => {}
        }
    }

    /// No monitor, no picture: ask how to log in to the system on the machine.
    fn ask_output(&mut self) {
        let Some(m) = self.machine() else { return };
        let old = self.logins.iter().find(|(n, _)| *n == m.target.name).map(|(_, t)| t.clone());
        let target = old.unwrap_or_else(|| {
            let address = m.os_address().or_else(|| m.address.clone()).unwrap_or_default();
            format!("{}@{address}", std::env::var("USER").unwrap_or_else(|_| "root".into()))
        });
        self.mode = Mode::Output { target, at: 0 };
    }

    fn key_output(&mut self, code: KeyCode, mut target: String, at: usize) {
        let at = match code {
            KeyCode::Esc => return self.mode = Mode::WebOn,
            KeyCode::Enter => {
                self.mode = Mode::Output { target: target.clone(), at };
                return self.run_output(target, Change::ALL[at]);
            }
            KeyCode::Up => at.saturating_sub(1),
            KeyCode::Down => (at + 1).min(Change::ALL.len() - 1),
            _ => {
                edit(&mut target, code);
                at
            }
        };
        self.mode = Mode::Output { target, at };
    }

    fn run_output(&mut self, target: String, what: Change) {
        let Some(name) = self.machine().map(|m| m.target.name.clone()) else { return };
        if !self.unlocked {
            return self.say(Kind::Warn, "locked: press Esc twice, then u, to change something on the machine");
        }
        if !output::good_target(&target) {
            return self.say(Kind::Bad, "this is no login for ssh. Like: USER@ADDRESS");
        }
        self.logins.retain(|(n, _)| *n != name);
        self.logins.push((name.clone(), target.clone()));
        // Back to the page after it. The choice must not wait for a second Enter.
        self.mode = Mode::WebOn;
        self.foreground = Some(Foreground::Output { name, target, what });
    }

    // ----- console ------------------------------------------------------------

    fn close_console(&mut self, i: usize) {
        self.input = false;
        if let Some(c) = self.machines[i].console.take() {
            c.stop();
            self.closing_consoles.push(c);
            self.record(&self.machines[i].target.name, "console closed");
        }
    }

    /// Open the console of the chosen machine.
    fn open_console(&mut self) {
        let Some(i) = self.current else { return };
        let m = &self.machines[i];
        // The worker found the machine and logged in. Only then it is sure that
        // the password is right, and the console can not cause failed logins.
        if m.address.is_none() || matches!(m.state, Some(State::Stopped(_))) {
            return self.say(Kind::Warn, "the machine was not reached yet, try again when its state is shown");
        }
        if m.console.is_none() {
            self.record(&m.target.name, "console opened");
            let o = &self.options;
            let c = Console::open(m.target.clone(), o.tools.clone(), o.settings.limits, o.console);
            self.machines[i].console = Some(c);
        }
    }

    pub fn console(&self) -> Option<&Console> {
        self.machine()?.console.as_ref()
    }

    fn check_sent(&mut self, all: bool) {
        if !all {
            self.say(Kind::Warn, "not sent: meshcmd can only send plain ASCII characters");
        }
    }

    fn scroll_console(&self, by: isize) {
        if let Some(c) = self.console() {
            c.scroll(by);
        }
    }

    /// Do keys go to the machine now?
    pub fn typing(&self) -> bool {
        self.input && self.screen == Screen::Console && !self.nav && matches!(self.mode, Mode::Normal) && self.console().is_some()
    }

    /// The command key, for example `Ctrl-]`.
    pub fn prefix_name(&self) -> String {
        format!("Ctrl-{}", ((self.options.prefix | 0x40) as char).to_ascii_lowercase())
    }

    fn turn_input_on(&mut self) {
        if !self.unlocked {
            return self.say(Kind::Warn, "locked: press u to unlock changes, then Enter to type");
        }
        self.input = true;
        self.say(Kind::Warn, format!("keys go to the machine. {} then . ends that", self.prefix_name()));
        self.scroll_console(isize::MIN / 2);
    }

    /// Keys while typing. Everything goes to the machine, except the command
    /// key and the one key after it.
    fn key_typing(&mut self, code: KeyCode, mods: KeyModifiers) {
        let is_prefix = mods.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char(c) if keys::ctrl_byte(c) == Some(self.options.prefix));
        if is_prefix && !self.command {
            self.command = true;
            return;
        }
        if std::mem::take(&mut self.command) && !is_prefix {
            match code {
                KeyCode::Char('.') | KeyCode::Esc => {
                    self.input = false;
                    self.say(Kind::Normal, "input off");
                }
                KeyCode::Char('[') => {
                    self.input = false;
                    self.say(Kind::Normal, "input off, scroll with the arrow keys. Enter types again");
                }
                KeyCode::Char('z') => self.zoom = !self.zoom,
                KeyCode::Char('p') => self.open_power(),
                KeyCode::Char('?') => self.mode = Mode::Help(0),
                KeyCode::Tab => self.nav = true,
                _ => self.say(Kind::Warn, format!("after {}: . input off, z zoom, p power, [ scroll, ? help, Tab screens", self.prefix_name())),
            }
            return;
        }
        if let Some(c) = self.console() {
            let cursor = c.screen().screen().application_cursor();
            if let Some(bytes) = keys::encode_key(code, mods, cursor) {
                c.scroll(isize::MIN / 2);
                let sent = c.send(bytes);
                self.check_sent(sent);
            }
        }
    }

    /// Keys on the Console screen that are not for the machine. `false` leaves
    /// a key to the other screens.
    fn key_console(&mut self, code: KeyCode) -> bool {
        let page = self.rows.saturating_sub(1).max(1) as isize;
        match (code, self.console()) {
            (KeyCode::Enter | KeyCode::Char('o'), None) => self.open_console(),
            (KeyCode::Enter, Some(_)) => self.turn_input_on(),
            (KeyCode::Char('x'), Some(_)) => {
                let i = self.current.expect("there is a console");
                self.close_console(i);
                self.zoom = false;
                self.say(Kind::Normal, "console closed");
            }
            (KeyCode::Char('z'), _) => self.zoom = !self.zoom,
            (KeyCode::Up, _) => self.scroll_console(1),
            (KeyCode::Down, _) => self.scroll_console(-1),
            (KeyCode::PageUp, _) => self.scroll_console(page),
            (KeyCode::PageDown, _) => self.scroll_console(-page),
            (KeyCode::Home, _) => self.scroll_console(isize::MAX / 2),
            (KeyCode::End, _) => self.scroll_console(isize::MIN / 2),
            (KeyCode::Esc, Some(c)) if c.scrolled() > 0 => self.scroll_console(isize::MIN / 2),
            (KeyCode::Esc, _) if self.zoom => self.zoom = false,
            _ => return false,
        }
        true
    }

    /// Choose a machine and show its information.
    fn connect(&mut self, i: usize) {
        if i >= self.machines.len() {
            return;
        }
        self.current = Some(i);
        if self.machines[i].handle.is_none() {
            self.start(i);
        } else if matches!(self.machines[i].state, Some(State::Lost { .. } | State::Stopped(_))) {
            self.send(i, Command::Read);
        }
        self.open(Screen::Info);
    }

    /// Is there a worker that asks this machine for its state?
    pub fn connected(&self, i: usize) -> bool {
        self.machines.get(i).is_some_and(|m| m.handle.is_some())
    }

    /// Stop asking a machine and close its console. Nothing on it changes.
    fn disconnect(&mut self, i: usize) {
        let m = &self.machines[i];
        let name = m.target.name.clone();
        if m.handle.is_none() {
            return self.say(Kind::Warn, format!("{name} is not connected"));
        }
        // The system on the machine may be reading it.
        if m.media.is_some() {
            return self.say(Kind::Warn, format!("an image is attached to {name}. Detach it first (Media screen)"));
        }
        // Its result must not get lost.
        if m.booting || matches!(m.state, Some(State::Busy(_))) {
            return self.say(Kind::Warn, format!("a change is running on {name}, wait for its result"));
        }
        self.close_console(i);
        let m = &mut self.machines[i];
        if let Some(h) = m.handle.take() {
            h.stop();
            self.closing.push(h);
        }
        // Old values would look like the present state. The chosen image and
        // the steps of the last start stay.
        let keep = (m.image.take(), m.second.take(), std::mem::take(&mut m.steps));
        *m = Machine::new(m.target.clone());
        (m.image, m.second, m.steps) = keep;
        self.current = Some(i);
        self.open(Screen::Machines);
        self.say(Kind::Good, format!("{name} disconnected"));
    }

    fn send(&mut self, i: usize, c: Command) {
        if !self.machines[i].handle.as_ref().is_some_and(|h| h.send(c)) {
            self.say(Kind::Bad, "this machine is not connected");
        }
    }

    fn open(&mut self, s: Screen) {
        if s != Screen::Machines && self.current.is_none() {
            return self.say(Kind::Warn, "choose a machine first (Enter)");
        }
        self.screen = s;
        self.nav = false;
        self.input = false;
        self.zoom = false;
        self.scroll = 0;
        self.at = if s == Screen::Machines { self.current.unwrap_or(0) } else { 0 };
        self.filter.clear();
        self.filtering = false;
    }

    /// The machine a key is about: the one under the cursor in the list, and
    /// the chosen one everywhere else.
    fn meant(&self) -> Option<usize> {
        if self.screen == Screen::Machines { (self.at < self.machines.len()).then_some(self.at) } else { self.current }
    }

    // ----- adding and changing machines ---------------------------------------

    fn form_for(target: Option<&Target>) -> Form {
        let mut f = Form { old: target.cloned(), ..Form::default() };
        let s = |t: &str| Secret(t.to_string());
        f.text[2] = s("admin");
        if let Some(t) = target {
            f.text = [s(&t.name), s(&t.addresses.join(", ")), s(&t.user), s(&t.pass_file), s("")];
        }
        f
    }

    /// Enter in the form.
    fn submit(&mut self, mut form: Form) {
        let [name, address, user, file, password] = form.text.clone().map(|s| s.0);
        let mut target = Target {
            name: name.trim().into(),
            addresses: address.split([',', ' ']).filter(|a| !a.is_empty()).map(str::to_string).collect(),
            user: user.trim().into(),
            pass_file: file.trim().into(),
            fingerprint: form.old.as_ref().and_then(|o| o.fingerprint),
            tls: form.old.as_ref().is_none_or(|o| o.tls),
        };
        let old = form.old.as_ref().map(|o| o.name.clone());
        let problem = if self.machines.iter().any(|m| m.target.name == target.name && Some(&m.target.name) != old.as_ref()) {
            Err("this name is used already".into())
        } else if !password.is_empty() && form.old.as_ref().is_none_or(|o| o.pass_file != target.pass_file) && !target.pass_file.is_empty() {
            Err("give a password file or a password, not both".into())
        } else if password.is_empty() {
            hosts::check(&target).and_then(|()| hosts::read_password(&hosts::expand_home(&target.pass_file)).map(drop))
        } else {
            // Its own file gets a name only when it is saved.
            target.pass_file = "/new".into();
            hosts::check(&target)
        };
        if let Err(e) = problem {
            form.error = e;
            self.mode = Mode::Form(form);
            return;
        }
        let draft = Draft { target, old, password: Secret(password) };
        // A certificate that was accepted stays, also at a new address.
        if draft.target.fingerprint.is_some() || !draft.target.tls { self.save(draft) } else { self.identify(draft) }
    }

    /// Look at the certificate in a thread, then ask.
    fn identify(&mut self, draft: Draft) {
        self.mode = Mode::Wait(format!("looking at the certificate of {} ...", draft.target.addresses.join(", ")));
        let (tx, curl, limits) = (self.tx.clone(), self.options.tools.curl.clone(), self.options.settings.limits);
        std::thread::spawn(move || {
            let found = draft.target.addresses.iter().find_map(|a| discover::identify(a, &curl, &limits));
            let _ = tx.send(Msg::Identified(Box::new(draft), found));
        });
    }

    fn ask_certificate(&mut self, mut draft: Draft, found: Option<Found>) {
        let before = draft.target.fingerprint;
        let n = |t: &str| (t.to_string(), Kind::Normal);
        let w = |t: &str| (t.to_string(), Kind::Warn);
        let (text, yes) = match found {
            None if draft.old.is_some() => {
                self.mode = Mode::Message("CERTIFICATE".into(), vec!["No AMT answers at the known addresses.".into(), "Nothing was changed.".into()]);
                return;
            }
            None => (
                vec![w("No AMT answers at this address now."), n("It can be saved without a certificate. The password is not sent before you accepted one (key c).")],
                "[ Save (y) ]",
            ),
            Some(Found { certificate: Some(f), address, version }) => {
                if before == Some(f) {
                    self.mode = Mode::Message("CERTIFICATE".into(), vec![format!("{address} shows the certificate you accepted."), f.to_string()]);
                    return;
                }
                draft.target.fingerprint = Some(f);
                draft.target.tls = true;
                let mut t = vec![n(&format!("{address}, {}", version.map_or("does not say that it is AMT".into(), |v| format!("AMT {v}")))), n("Certificate, SHA-256:"), (f.to_string(), Kind::Head)];
                if let Some(old) = before {
                    t.extend([("THIS IS ANOTHER CERTIFICATE THAN BEFORE:".into(), Kind::Bad), n(&old.to_string())]);
                    t.push(w("Accept it only if AMT was set up again on this machine. Otherwise it may be another machine."));
                }
                t.push(n("The password is sent only to a machine that shows this certificate."));
                (t, "[ Trust (y) ]")
            }
            Some(Found { certificate: None, address, version }) => {
                draft.target.fingerprint = None;
                draft.target.tls = false;
                let t = vec![
                    n(&format!("{address}, AMT {}", version.unwrap_or_default())),
                    ("NO TLS".into(), Kind::Bad),
                    w("This machine has no encryption. Others on the network can read and change what is sent, and it can not be recognised by a certificate."),
                ];
                (t, "[ Use it anyway (y) ]")
            }
        };
        self.mode = Mode::Ask { title: format!("CERTIFICATE: {}", draft.target.name), text, yes, then: Do::Save(draft) };
    }

    /// Write a machine to the list, and to the screen.
    fn save(&mut self, mut draft: Draft) {
        let list = &self.options.list;
        let mut made = None;
        let result = (|| {
            if !draft.password.0.is_empty() {
                // Always in our own folder, not beside a list kept elsewhere.
                let dir = hosts::default_path().and_then(|p| p.parent().map(|d| d.join("pass"))).ok_or("no HOME for the password file")?;
                let file = hosts::new_password_file(&dir, &draft.target.name, &draft.password.0)?;
                draft.target.pass_file = file.display().to_string();
                made = Some(file);
            }
            match &draft.old {
                Some(old) => hosts::update(list, old, &draft.target),
                None => hosts::add(list, &draft.target),
            }
        })();
        if let Err(e) = result {
            // No password stays behind without a machine that uses it.
            if let Some(f) = made {
                let _ = std::fs::remove_file(f);
            }
            self.mode = Mode::Message("NOT SAVED".into(), vec![e]);
            return;
        }
        self.mode = Mode::Normal;
        let what = if draft.old.is_some() { "changed in the list" } else { "added to the list" };
        self.record(&draft.target.name, what);
        draft.target.pass_file = hosts::expand_home(&draft.target.pass_file);
        match draft.old.and_then(|old| self.machines.iter().position(|m| m.target.name == old)) {
            Some(i) => {
                self.machines[i].target = draft.target.clone();
                // The worker still has the old values.
                if self.machines[i].handle.is_some() {
                    self.start(i);
                }
            }
            None => {
                self.machines.push(Machine::new(draft.target.clone()));
                self.open(Screen::Machines);
                self.at = self.machines.len() - 1;
            }
        }
        self.say(Kind::Good, format!("{} {what}", draft.target.name));
    }

    /// A change of the list. It is on this computer only, so a missing audit
    /// log does not stop it.
    fn record(&self, name: &str, line: &str) {
        if let Some(d) = &self.options.settings.audit_dir {
            let _ = audit::record(d, name, line);
        }
    }

    fn remove(&mut self, name: &str) {
        if let Err(e) = hosts::remove(&self.options.list, name) {
            self.mode = Mode::Message("NOT REMOVED".into(), vec![e]);
            return;
        }
        self.record(name, "removed from the list");
        let Some(i) = self.machines.iter().position(|m| m.target.name == name) else { return };
        self.close_console(i);
        if let Some(h) = self.machines.remove(i).handle {
            h.stop();
            self.closing.push(h);
        }
        self.current = match self.current {
            Some(c) if c == i => None,
            Some(c) if c > i => Some(c - 1),
            c => c,
        };
        self.open(Screen::Machines);
        self.at = i.min(self.machines.len().saturating_sub(1));
        self.say(Kind::Good, format!("{name} removed from the list. Its password file is still there."));
    }

    fn scan(&mut self, network: String) {
        if let Err(e) = discover::addresses(&network) {
            return self.say(Kind::Bad, e);
        }
        self.mode = Mode::Wait(format!("asking every address in {network} ..."));
        let (tx, curl, limits) = (self.tx.clone(), self.options.tools.curl.clone(), self.options.settings.limits);
        std::thread::spawn(move || {
            let r = discover::scan(&network, &curl, &limits);
            let _ = tx.send(Msg::Scanned(network, r));
        });
    }

    /// The machine of the list with this certificate.
    pub fn known(&self, f: Option<Fingerprint>) -> Option<usize> {
        self.machines.iter().position(|m| f.is_some() && m.target.fingerprint == f)
    }

    /// Enter on a line of the scan result.
    fn take_found(&mut self, f: Found) {
        let Some(i) = self.known(f.certificate) else {
            let mut form = App::form_for(None);
            form.text[1] = Secret(f.address);
            self.mode = Mode::Form(form);
            return;
        };
        let mut t = self.machines[i].target.clone();
        if t.addresses.contains(&f.address) {
            self.mode = Mode::Normal;
            return self.say(Kind::Normal, format!("{} is in the list with this address", t.name));
        }
        // The same certificate, so it is the same machine. The old address
        // stays as a second place to look: AMT can move back to it.
        t.addresses.insert(0, f.address);
        self.save(Draft { old: Some(t.name.clone()), target: t, password: Secret::default() });
    }

    // ----- power --------------------------------------------------------------

    fn open_power(&mut self) {
        let Some(i) = self.meant() else { return self.say(Kind::Warn, "choose a machine first (Enter)") };
        // The power menu is always about the chosen machine.
        if self.current != Some(i) || self.machines[i].handle.is_none() {
            return self.say(Kind::Warn, format!("connect to {} first (Enter)", self.machines[i].target.name));
        }
        self.mode = Mode::Power { at: 0, boot: BootDevice::Normal };
    }

    /// Enter in the power menu: the actions first, then the boot devices.
    fn power_item(&mut self, at: usize, boot: BootDevice) {
        let Some(m) = self.machine() else { return };
        let Some(&action) = PowerAction::ALL.get(at) else {
            let b = BootDevice::ALL[at - PowerAction::ALL.len()];
            if m.can_boot(b) {
                self.mode = Mode::Power { at, boot: b };
            } else {
                self.say(Kind::Warn, "this machine does not support that");
            }
            return;
        };
        if !matches!(m.state, Some(State::Ready)) {
            return self.say(Kind::Warn, "the machine is not ready, nothing was sent");
        }
        if !m.offers(action) {
            return self.say(Kind::Warn, format!("AMT does not offer \"{}\" in the present state", action.label()));
        }
        if !self.unlocked {
            return self.say(Kind::Warn, "locked: press u to unlock changes");
        }
        let name = &m.target.name;
        let mut text = vec![(format!("{}: {name} ({}) now?", action.label(), m.address.as_deref().unwrap_or("?")), Kind::Head)];
        if action != PowerAction::On {
            text.push(("The running system is not shut down cleanly.".into(), Kind::Warn));
        }
        if matches!(action, PowerAction::Off | PowerAction::Cycle) && m.media.is_some() {
            text.push(("The attached image is detached. To start from it again, use the Media screen.".into(), Kind::Warn));
        }
        // A machine that is turned off does not start, so no device then.
        let boot = if action == PowerAction::Off { BootDevice::Normal } else { boot };
        if boot != BootDevice::Normal {
            text.push((format!("It starts from: {}, once.", boot.label()), Kind::Normal));
        }
        if boot == BootDevice::BiosSetup {
            text.push(("BIOS setup may be graphical. Then it needs a screen at the machine.".into(), Kind::Normal));
        }
        if boot == BootDevice::OnConsole && m.console.is_none() {
            text.push(("The console is not open, so you will not see the menu.".into(), Kind::Warn));
        }
        self.mode = Mode::Ask { title: format!("CONFIRM: {name}"), text, yes: "[ Run (y) ]", then: Do::Power(action, boot) };
    }

    fn yes(&mut self, then: Do) {
        self.mode = Mode::Normal;
        match then {
            Do::Power(action, boot) => {
                let Some(i) = self.current else { return };
                self.say(Kind::Normal, format!("{}: {} ...", self.machines[i].target.name, action.label()));
                // AMT can refuse these while a console is open. A reset is
                // fine, and there the console should miss nothing.
                if matches!(action, PowerAction::Off | PowerAction::Cycle) {
                    self.machines[i].console.iter().for_each(|c| c.pause(true));
                    self.machines[i].media.iter().for_each(|m| m.detach());
                }
                self.send(i, Command::Power { action, boot, asked: Instant::now() });
            }
            Do::Save(draft) => self.save(draft),
            Do::Remove(name) => self.remove(&name),
            Do::Quit => self.quit = true,
            Do::Detach => {
                if let Some(m) = self.machine().and_then(|m| m.media.as_ref()) {
                    m.detach();
                    self.say(Kind::Normal, "detaching the image ...");
                }
            }
            Do::Image => {
                let Some(i) = self.current else { return };
                let m = &mut self.machines[i];
                let Some(image) = m.image.clone() else { return };
                m.console.iter().for_each(|c| c.pause(true));
                (m.booting, m.steps) = (true, vec![]);
                let second = m.second.clone();
                self.say(Kind::Normal, format!("{}: starting from the image ...", self.machines[i].target.name));
                self.send(i, Command::Image { image, second, asked: Instant::now() });
            }
        }
    }

    // ----- events -------------------------------------------------------------

    /// The events that match the filter.
    pub fn events(&self) -> Vec<&Event> {
        let f = self.filter.to_lowercase();
        let hit = |e: &&Event| f.is_empty() || [&e.time, &e.source, &e.text].iter().any(|t| t.to_lowercase().contains(&f));
        self.machine().and_then(|m| m.events.as_ref()).map(|l| l.iter().filter(hit).collect()).unwrap_or_default()
    }

    /// Rows the cursor can be on.
    fn length(&self) -> usize {
        match self.screen {
            Screen::Machines => self.machines.len(),
            Screen::Info | Screen::Console | Screen::Media => 0,
            Screen::Events => self.events().len(),
        }
    }

    fn go(&mut self, by: isize) {
        // Info has no cursor, its text scrolls. `ui` limits the scrolling.
        if self.screen == Screen::Info {
            self.scroll = self.scroll.saturating_add_signed(by);
        } else {
            self.at = self.at.saturating_add_signed(by).min(self.length().saturating_sub(1));
        }
    }

    // ----- input --------------------------------------------------------------

    pub fn key(&mut self, code: KeyCode, mods: KeyModifiers) {
        self.touched = Instant::now();
        // First of all, because Ctrl-C is for the machine then.
        if self.typing() {
            return self.key_typing(code, mods);
        }
        if mods.contains(KeyModifiers::CONTROL) {
            if code == KeyCode::Char('c') {
                // The second time is a yes.
                if matches!(self.mode, Mode::Ask { then: Do::Quit, .. }) { self.quit = true } else { self.ask_quit() }
            }
            return;
        }
        // Taken out, so that the parts below can put a new one in.
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal if self.filtering => self.key_filter(code),
            Mode::Normal => self.key_normal(code),
            // Any key closes these.
            Mode::Message(..) => {}
            // The drawing keeps the line inside the text.
            Mode::Help(at) => match code {
                KeyCode::Up => self.mode = Mode::Help(at.saturating_sub(1)),
                KeyCode::Down => self.mode = Mode::Help(at + 1),
                KeyCode::PageUp => self.mode = Mode::Help(at.saturating_sub(8)),
                KeyCode::PageDown => self.mode = Mode::Help(at + 8),
                _ => {}
            },
            Mode::Wait(w) => {
                if code != KeyCode::Esc {
                    self.mode = Mode::Wait(w);
                }
            }
            Mode::Ask { title, text, yes, then } => match code {
                KeyCode::Char('y') => self.yes(then),
                KeyCode::Esc | KeyCode::Char('n') => self.say(Kind::Normal, "cancelled, nothing was changed"),
                _ => self.mode = Mode::Ask { title, text, yes, then },
            },
            Mode::Power { at, boot } => self.key_power(code, at, boot),
            Mode::Form(form) => self.key_form(code, form),
            Mode::Scan(mut text) => match code {
                KeyCode::Esc => {}
                KeyCode::Enter => {
                    self.mode = Mode::Scan(text.clone());
                    self.scan(text.trim().to_string());
                }
                _ => {
                    edit(&mut text, code);
                    self.mode = Mode::Scan(text);
                }
            },
            Mode::Files { dir, list, at, second } => self.key_files(code, dir, list, at, second),
            Mode::WebOn => self.key_web(code),
            Mode::Output { target, at } => self.key_output(code, target, at),
            Mode::WebWhere { list, at } => {
                let at = match code {
                    KeyCode::Esc | KeyCode::Char('w' | 'q') => return,
                    KeyCode::Enter => return self.start_web(list[at].clone()),
                    KeyCode::Up => at.saturating_sub(1),
                    KeyCode::Down => (at + 1).min(list.len() - 1),
                    _ => at,
                };
                self.mode = Mode::WebWhere { list, at };
            }
            Mode::Found { network, list, at } => {
                let at = match code {
                    KeyCode::Esc => return,
                    KeyCode::Enter => return self.take_found(list[at].clone()),
                    KeyCode::Up => at.saturating_sub(1),
                    KeyCode::Down => (at + 1).min(list.len() - 1),
                    _ => at,
                };
                self.mode = Mode::Found { network, list, at };
            }
        }
    }

    fn key_power(&mut self, code: KeyCode, at: usize, boot: BootDevice) {
        let last = PowerAction::ALL.len() + BootDevice::ALL.len() - 1;
        let at = match code {
            KeyCode::Esc | KeyCode::Char('p' | 'q') => return,
            KeyCode::Up => at.saturating_sub(1),
            KeyCode::Down => (at + 1).min(last),
            _ => at,
        };
        self.mode = Mode::Power { at, boot };
        match code {
            KeyCode::Enter | KeyCode::Char(' ') => self.power_item(at, boot),
            KeyCode::Char('u') => self.toggle_lock(),
            _ => {}
        }
    }

    fn key_form(&mut self, code: KeyCode, mut form: Form) {
        let n = FIELDS.len();
        match code {
            KeyCode::Esc => return self.say(Kind::Normal, "cancelled, nothing was changed"),
            KeyCode::Enter => return self.submit(form),
            KeyCode::Tab | KeyCode::Down => form.at = (form.at + 1) % n,
            KeyCode::BackTab | KeyCode::Up => form.at = (form.at + n - 1) % n,
            _ => edit(&mut form.text[form.at].0, code),
        }
        self.mode = Mode::Form(form);
    }

    fn key_filter(&mut self, code: KeyCode) {
        match code {
            KeyCode::Enter => self.filtering = false,
            KeyCode::Esc => {
                self.filtering = false;
                self.filter.clear();
            }
            _ => edit(&mut self.filter, code),
        }
        (self.at, self.scroll) = (0, 0);
    }

    fn toggle_lock(&mut self) {
        self.unlocked = !self.unlocked;
        self.input &= self.unlocked;
        let (kind, text) = if self.unlocked { (Kind::Warn, "UNLOCKED: power changes are possible") } else { (Kind::Normal, "locked") };
        self.say(kind, text);
    }

    fn key_normal(&mut self, code: KeyCode) {
        if self.nav {
            match code {
                KeyCode::Up => return self.nav_at = self.nav_at.saturating_sub(1),
                KeyCode::Down => return self.nav_at = (self.nav_at + 1).min(NAV.len() - 1),
                KeyCode::Enter | KeyCode::Right => return self.open(NAV[self.nav_at]),
                KeyCode::Esc => return self.nav = false,
                _ => {}
            }
        }
        if self.screen == Screen::Console && self.key_console(code) || self.screen == Screen::Media && self.key_media(code) {
            return;
        }
        let page = self.rows.saturating_sub(1).max(1) as isize;
        match code {
            KeyCode::Char('q') => self.ask_quit(),
            KeyCode::Char('?') => self.mode = Mode::Help(0),
            KeyCode::Char('u') => self.toggle_lock(),
            KeyCode::Char('p') => self.open_power(),
            KeyCode::Char('w') => self.open_web(),
            KeyCode::Char('d') => self.details = !self.details,
            KeyCode::Char('D') => match self.meant() {
                Some(i) => self.disconnect(i),
                None => self.say(Kind::Warn, "no machine chosen"),
            },
            KeyCode::Char('e') => self.export(),
            KeyCode::Char('m') => self.open(Screen::Machines),
            KeyCode::Char('i') => self.open(Screen::Info),
            KeyCode::Char('v') => self.open(Screen::Events),
            KeyCode::Char('b') => self.open(Screen::Media),
            KeyCode::Char('o') => {
                self.open(Screen::Console);
                self.open_console();
            }
            KeyCode::Char(c @ '1'..='9') => self.connect(c as usize - '1' as usize),
            KeyCode::Char('r') => match self.meant() {
                Some(i) if self.machines[i].handle.is_some() => {
                    self.send(i, Command::Read);
                    self.say(Kind::Normal, "reading again ...");
                }
                _ => self.say(Kind::Warn, "connect first (Enter)"),
            },
            KeyCode::Char('c') => {
                if let Some(i) = self.meant() {
                    self.identify(Draft::of(&self.machines[i].target));
                }
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left => {
                self.nav = true;
                self.nav_at = NAV.iter().position(|s| *s == self.screen).unwrap_or(0);
            }
            KeyCode::Up => self.go(-1),
            KeyCode::Down => self.go(1),
            KeyCode::PageUp => self.go(-page),
            KeyCode::PageDown => self.go(page),
            KeyCode::Home => self.go(-1_000_000),
            KeyCode::End => self.go(1_000_000),
            _ if self.screen == Screen::Machines => self.key_machines(code),
            KeyCode::Char('/') if self.screen == Screen::Events => self.filtering = true,
            KeyCode::Esc if self.screen == Screen::Events && !self.filter.is_empty() => self.filter.clear(),
            KeyCode::Esc => self.open(Screen::Machines),
            _ => {}
        }
    }

    fn key_machines(&mut self, code: KeyCode) {
        match (code, self.meant()) {
            (KeyCode::Char('a'), _) => self.mode = Mode::Form(App::form_for(None)),
            (KeyCode::Char('s'), _) => self.mode = Mode::Scan(own_network()),
            (KeyCode::Enter, Some(i)) => self.connect(i),
            (KeyCode::Char('E'), Some(i)) => self.mode = Mode::Form(App::form_for(Some(&self.machines[i].target))),
            (KeyCode::Char('x') | KeyCode::Delete, Some(i)) => {
                let name = self.machines[i].target.name.clone();
                if self.machines[i].media.is_some() {
                    return self.say(Kind::Warn, format!("an image is attached to {name}. Detach it first (Media screen)"));
                }
                let text = vec![(format!("Remove {name} from the list?"), Kind::Head), ("Nothing on the machine is changed.".into(), Kind::Normal)];
                self.mode = Mode::Ask { title: "REMOVE".into(), text, yes: "[ Remove (y) ]", then: Do::Remove(name) };
            }
            _ => {}
        }
    }

    /// Pasted text goes into the field that is open, and nowhere else: as keys
    /// it could start anything.
    pub fn paste(&mut self, text: &str) {
        self.touched = Instant::now();
        if self.typing() {
            // As if it was typed: Enter is a carriage return.
            let bytes = text.replace("\r\n", "\r").replace('\n', "\r").into_bytes();
            let sent = self.console().is_none_or(|c| c.send(bytes));
            return self.check_sent(sent);
        }
        let clean = text.lines().next().unwrap_or_default().trim().to_string();
        match &mut self.mode {
            Mode::Form(f) => f.text[f.at].0.push_str(&clean),
            Mode::Scan(s) | Mode::Output { target: s, .. } => s.push_str(&clean),
            // A path that was copied somewhere else.
            Mode::Files { second, .. } => {
                let second = *second;
                self.choose(Path::new(&hosts::expand_home(&clean)), second);
            }
            Mode::Normal if self.filtering => self.filter.push_str(&clean),
            _ => {}
        }
    }

    /// `true` if something may have changed on the screen.
    pub fn mouse(&mut self, m: MouseEvent) -> bool {
        // The wheel scrolls the console, also while typing. It never becomes
        // a key for the machine.
        if self.screen == Screen::Console && matches!(self.mode, Mode::Normal) {
            let by = match m.kind {
                MouseEventKind::ScrollUp => 3,
                MouseEventKind::ScrollDown => -3,
                _ => 0,
            };
            if by != 0 {
                self.scroll_console(by);
                return true;
            }
        }
        let code = match m.kind {
            MouseEventKind::ScrollUp => KeyCode::Up,
            MouseEventKind::ScrollDown => KeyCode::Down,
            MouseEventKind::Down(MouseButton::Left) => return self.click(m.column.into(), m.row.into()),
            _ => return false,
        };
        self.key(code, KeyModifiers::NONE);
        true
    }

    fn click(&mut self, x: usize, y: usize) -> bool {
        self.touched = Instant::now();
        let Some((_, hit)) = self.hits.iter().rev().find(|(r, _)| r.contains(x, y)).copied() else { return false };
        match hit {
            Hit::Key(k) => {
                // A button is never a key for the machine.
                let typing = std::mem::take(&mut self.input);
                self.key(k, KeyModifiers::NONE);
                self.input |= typing && self.screen == Screen::Console && self.unlocked;
            }
            // Not as the key q, which is a letter while a filter is typed.
            Hit::Quit => self.ask_quit(),
            Hit::Help => self.mode = Mode::Help(0),
            Hit::Scan => self.mode = Mode::Scan(own_network()),
            Hit::InputOff => self.input = false,
            Hit::Nav(i) => self.open(NAV[i]),
            Hit::Tab(i) => self.connect(i),
            Hit::Row(i) => {
                self.nav = false;
                // The first click selects, the second one opens.
                if self.screen == Screen::Machines && self.at == i { self.connect(i) } else { self.at = i }
            }
            Hit::Item(i) => match &mut self.mode {
                Mode::Form(f) => f.at = i,
                Mode::Output { at, .. } => *at = i,
                Mode::Found { at, .. } if *at != i => *at = i,
                Mode::Files { at, .. } | Mode::WebWhere { at, .. } if *at != i => *at = i,
                Mode::Found { .. } | Mode::Files { .. } | Mode::WebWhere { .. } => self.key(KeyCode::Enter, KeyModifiers::NONE),
                Mode::Power { boot, .. } => {
                    let boot = *boot;
                    self.mode = Mode::Power { at: i, boot };
                    self.power_item(i, boot);
                }
                _ => {}
            },
            Hit::Nothing => {}
        }
        true
    }

    /// Save the open screen as text.
    fn export(&mut self) {
        let name = if self.screen == Screen::Machines { "machines" } else { self.machine().map_or("", |m| &m.target.name) };
        let lines: Vec<String> = match self.console() {
            // The whole text that was kept, not only what is visible.
            Some(c) if self.screen == Screen::Console => c.text(),
            _ => crate::ui::content(self, 200).into_iter().map(|l| l.into_iter().map(|(t, _)| t).collect()).collect(),
        };
        let r = match &self.options.export_dir {
            Some(d) => crate::export::write(d, name, self.screen.title(), &lines).map_err(|e| e.to_string()),
            None => Err("no HOME, use --export-dir".into()),
        };
        match r {
            Ok(p) => self.say(Kind::Good, format!("saved {}", p.display())),
            Err(e) => self.say(Kind::Bad, format!("not saved: {e}")),
        }
    }
}

/// One key in a text field.
fn edit(text: &mut String, code: KeyCode) {
    match code {
        KeyCode::Char(c) => text.push(c),
        KeyCode::Backspace => drop(text.pop()),
        _ => {}
    }
}

/// The network of this computer, as a proposal for the scan. Connecting a UDP
/// socket sends nothing, but the system chooses the network port for it.
fn own_network() -> String {
    let ip = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| s.connect("192.0.2.1:9").and_then(|()| s.local_addr())).map(|a| a.ip());
    match ip {
        Ok(std::net::IpAddr::V4(ip)) => format!("{}.{}.{}.0/24", ip.octets()[0], ip.octets()[1], ip.octets()[2]),
        _ => String::new(),
    }
}

/// The browser of TetronOS. It draws in the terminal.
pub const LADYBIRD: &str = "tetron-ladybird";

pub fn in_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.is_absolute() && d.join(program).is_file()))
}

/// Is there a desktop that a browser window could open on?
pub fn has_desktop() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|v| std::env::var_os(v).is_some_and(|s| !s.is_empty())) && in_path("xdg-open")
}
