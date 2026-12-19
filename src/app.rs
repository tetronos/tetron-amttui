//! State of the screens, and what keys and clicks do. Nothing is drawn here,
//! see `ui.rs`.
//!
//! The screens never wait for a machine: each machine in use has a worker
//! (`machine.rs`), and other slow jobs run in threads. All of them report with
//! a `Msg`.

use crate::canvas::{Kind, Rect};
use crate::keys;
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};
use tetron_amttui::amt::{BootDevice, Capabilities, Event, Features, Power, PowerAction, Target, Tools};
use tetron_amttui::console::{self, Console};
use tetron_amttui::discover::{self, Fingerprint, Found};
use tetron_amttui::inventory::{self, Inventory};
use tetron_amttui::machine::{self, Command, Handle, News, Settings, State};
use tetron_amttui::{audit, hosts};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Machines,
    Info,
    Console,
    Events,
}

pub const NAV: [Screen; 4] = [Screen::Machines, Screen::Info, Screen::Console, Screen::Events];

impl Screen {
    pub fn title(self) -> &'static str {
        match self {
            Screen::Machines => "Machines",
            Screen::Info => "Info",
            Screen::Console => "Console",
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
}

/// What is on top of the screen.
#[derive(Debug, Clone)]
pub enum Mode {
    Normal,
    Help,
    Message(String, Vec<String>),
    /// A question. `y` or a click says yes, Enter does not.
    Ask { title: String, text: Vec<(String, Kind)>, yes: &'static str, then: Do },
    /// Row of the cursor, and the boot device that is chosen.
    Power { at: usize, boot: BootDevice },
    Form(Form),
    /// The network that is typed.
    Scan(String),
    Found { network: String, list: Vec<Found>, at: usize },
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
    }

    /// Tell all workers to end. The main loop waits for `workers_left`.
    pub fn stop_all(&mut self) {
        for m in &mut self.machines {
            self.closing.extend(m.handle.take());
            self.closing_consoles.extend(m.console.take());
        }
        self.closing_consoles.iter().for_each(Console::stop);
        self.closing.iter().for_each(Handle::stop);
    }

    pub fn workers_left(&mut self) -> usize {
        self.closing.retain(|h| !h.finished());
        self.closing_consoles.retain(|c| !c.finished());
        self.closing.len() + self.closing_consoles.len()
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
            News::State(s) => {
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
        *m = Machine { run, state: Some(State::Searching), ..Machine::new(m.target.clone()) };
        let news = move |n| drop(tx.send(Msg::News(run, n)));
        m.handle = Some(machine::start(m.target.clone(), self.options.tools.clone(), self.options.settings.clone(), news));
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
                KeyCode::Char('?') => self.mode = Mode::Help,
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
                }
                self.send(i, Command::Power { action, boot, asked: Instant::now() });
            }
            Do::Save(draft) => self.save(draft),
            Do::Remove(name) => self.remove(&name),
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
            Screen::Info | Screen::Console => 0,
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
                self.quit = true;
            }
            return;
        }
        // Taken out, so that the parts below can put a new one in.
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal if self.filtering => self.key_filter(code),
            Mode::Normal => self.key_normal(code),
            // Any key closes these.
            Mode::Help | Mode::Message(..) => {}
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
        if self.screen == Screen::Console && self.key_console(code) {
            return;
        }
        let page = self.rows.saturating_sub(1).max(1) as isize;
        match code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('u') => self.toggle_lock(),
            KeyCode::Char('p') => self.open_power(),
            KeyCode::Char('d') => self.details = !self.details,
            KeyCode::Char('e') => self.export(),
            KeyCode::Char('m') => self.open(Screen::Machines),
            KeyCode::Char('i') => self.open(Screen::Info),
            KeyCode::Char('v') => self.open(Screen::Events),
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
            Mode::Scan(s) => s.push_str(&clean),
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
                Mode::Found { at, .. } if *at != i => *at = i,
                Mode::Found { .. } => self.key(KeyCode::Enter, KeyModifiers::NONE),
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
