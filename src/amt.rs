//! What an AMT machine is, and what it says about itself.
//!
//! Every question goes through a `Link`. A `Link` only exists after the
//! certificate and the login were checked. So the password can not reach the
//! wrong machine, and a wrong password is tried once and not again for every
//! question. AMT counts failed logins and reports an attack after some.

use crate::discover::{self, Fingerprint, Limits, Search};
use crate::inventory::Inventory;
use crate::meshcmd::{self, Action, Login, Reply, Tool};
use crate::proc::Failed;
use crate::wsman::{self, Client};
use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

/// A machine from the host list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    /// Where its AMT may be, the most likely one first.
    pub addresses: Vec<String>,
    pub user: String,
    /// File with the password in the first line. The password itself is read
    /// for each connection and is never part of this struct.
    pub pass_file: String,
    /// Certificate the user accepted. `None` until then.
    pub fingerprint: Option<Fingerprint>,
    /// `false` only if the user allowed a machine without TLS.
    pub tls: bool,
}

/// The outside programs in use.
#[derive(Debug, Clone)]
pub struct Tools {
    pub meshcmd: Tool,
    pub curl: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No AMT at any known address. Often this is over after some seconds.
    NotFound,
    WrongCertificate { address: String, seen: Fingerprint },
    /// The user has not accepted a certificate for this machine yet.
    NotPinned,
    /// Never try again by itself after this one.
    LoginRefused,
    /// It was there, but did not answer in time.
    NoAnswer(String),
    /// AMT said no, and nothing was changed.
    Refused(String),
    /// A change was sent, and we do not know whether it happened.
    Unknown(String),
    /// AMT accepted a change, but the new state was not seen.
    Unconfirmed(String),
    /// An answer we do not understand.
    Unexpected(String),
    /// A problem on this computer.
    Local(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotFound => write!(f, "AMT not found at the known addresses"),
            Error::WrongCertificate { address, .. } => write!(f, "{address} shows a different certificate. Password not sent."),
            Error::NotPinned => write!(f, "no certificate accepted for this machine yet. Password not sent."),
            Error::LoginRefused => write!(f, "AMT refused the login. Check the user and the password file."),
            Error::NoAnswer(m) => write!(f, "AMT did not answer: {m}"),
            Error::Refused(m) => write!(f, "AMT did not do it: {m}"),
            Error::Unknown(m) => write!(f, "not certain whether it was done, look at the machine: {m}"),
            Error::Unconfirmed(m) => write!(f, "accepted by AMT, but not confirmed: {m}"),
            Error::Unexpected(m) => write!(f, "unexpected answer: {m}"),
            Error::Local(m) => write!(f, "{m}"),
        }
    }
}

impl From<wsman::Error> for Error {
    fn from(e: wsman::Error) -> Error {
        match e {
            wsman::Error::LoginRefused => Error::LoginRefused,
            wsman::Error::NoAnswer(m) => Error::NoAnswer(m),
            wsman::Error::Refused(m) => Error::Unexpected(m),
            wsman::Error::Local(m) => Error::Local(m),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Power {
    On,
    Sleep,
    Off,
    /// A state between these, with the words of `meshcmd`.
    Other(String),
}

/// Whether parts of AMT are turned on, and when it asks for a code that is
/// shown on the screen of the machine. `None` means it was not mentioned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Features {
    pub consent: Option<String>,
    pub redirection: Option<bool>,
    pub sol: Option<bool>,
    pub ider: Option<bool>,
    pub kvm: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// As the machine reports it.
    pub time: String,
    pub source: String,
    pub text: String,
}

/// What the machine can be told. The menus show only this.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// Numbers of the power states that can be requested now. 2 on, 5 power
    /// cycle, 8 off, 10 reset, 11 diagnostic interrupt. The list depends on
    /// the present state of the machine.
    pub power: Vec<u8>,
    /// Names of the boot abilities, for example `IDER`, `SOL`, `ForcePXEBoot`.
    pub boot: Vec<String>,
}

/// A machine that was found, recognised and that accepted the login.
pub struct Link<'a> {
    target: &'a Target,
    tools: &'a Tools,
    limits: Limits,
    address: String,
    password: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    On,
    Off,
    Cycle,
    Reset,
}

impl PowerAction {
    pub const ALL: [PowerAction; 4] = [PowerAction::On, PowerAction::Off, PowerAction::Cycle, PowerAction::Reset];

    /// The number AMT uses, as in `Capabilities::power`.
    pub fn number(self) -> u8 {
        match self {
            PowerAction::On => 2,
            PowerAction::Off => 8,
            PowerAction::Cycle => 5,
            PowerAction::Reset => 10,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PowerAction::On => "Power on",
            PowerAction::Off => "Power off (hard)",
            PowerAction::Cycle => "Power cycle",
            PowerAction::Reset => "Reset (hard)",
        }
    }

    /// The state the machine is in afterwards.
    pub fn goal(self) -> Power {
        if self == PowerAction::Off { Power::Off } else { Power::On }
    }

    fn flag(self) -> &'static str {
        match self {
            PowerAction::On => "--poweron",
            PowerAction::Off => "--poweroff",
            PowerAction::Cycle => "--powercycle",
            PowerAction::Reset => "--reset",
        }
    }
}

/// What the machine starts from next time, once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootDevice {
    Normal,
    Network,
    Disk,
    BiosSetup,
    /// The normal start, with the text of the BIOS and the boot menu on the
    /// console. AMT does not allow it together with another device.
    OnConsole,
    /// The image that this program has attached. Not in the menu: it only makes
    /// sense as a part of booting an image, see `machine.rs`.
    AttachedImage,
}

impl BootDevice {
    pub const ALL: [BootDevice; 5] = [BootDevice::Normal, BootDevice::OnConsole, BootDevice::Network, BootDevice::Disk, BootDevice::BiosSetup];

    pub fn label(self) -> &'static str {
        match self {
            BootDevice::Normal => "normal",
            BootDevice::Network => "network (PXE)",
            BootDevice::Disk => "disk",
            BootDevice::BiosSetup => "BIOS setup",
            BootDevice::OnConsole => "normal, boot menu on console",
            BootDevice::AttachedImage => "the attached image",
        }
    }

    /// The name in `Capabilities::boot`, or `None` if it always works.
    pub fn needs(self) -> Option<&'static str> {
        match self {
            BootDevice::Normal => None,
            BootDevice::Network => Some("ForcePXEBoot"),
            BootDevice::Disk => Some("ForceHardDriveBoot"),
            BootDevice::BiosSetup => Some("BIOSSetup"),
            BootDevice::OnConsole => Some("SOL"),
            BootDevice::AttachedImage => Some("IDER"),
        }
    }

    fn word(self) -> Option<&'static str> {
        match self {
            // `meshcmd` can not do the second one, see `prepare`.
            BootDevice::Normal | BootDevice::OnConsole => None,
            BootDevice::AttachedImage => Some("ider-cdrom"),
            BootDevice::Network => Some("pxe"),
            BootDevice::Disk => Some("hdd"),
            BootDevice::BiosSetup => Some("bios"),
        }
    }
}

/// How patient a power change is.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    /// How often to ask while AMT says it is not ready.
    pub tries: u32,
    /// Wait between two of these.
    pub gap: Duration,
    /// Time for the machine to reach the new state.
    pub confirm: Duration,
    /// Wait between two looks at the state.
    pub look: Duration,
}

impl Default for Patience {
    /// On the test machine AMT was not ready for up to 80 s after a console
    /// session had ended, so it is asked for two minutes. After a reset AMT was
    /// once away for more than two minutes.
    fn default() -> Self {
        let s = Duration::from_secs;
        Patience { tries: 9, gap: s(15), confirm: s(180), look: s(3) }
    }
}

/// What is going on during a power change, in words for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Note(String),
    /// AMT took the request. From now on the machine can start.
    Accepted(String),
}

/// What `meshcmd` said to a power change.
enum Said {
    Done,
    /// Nothing was changed, asking again can help.
    NotReady(String),
    /// Nothing was changed, asking again does not help.
    No(String),
}

/// Sort the words of `meshcmd` for a power change. See `performAmtPowerAction`
/// in `meshcmd.js`. Only `SUCCESS` means that the request was accepted.
fn parse_change(text: &str) -> Said {
    let line = text.trim().lines().last().unwrap_or_default().trim().to_string();
    // These steps come before the power request, and they fail when the
    // connection breaks between two steps.
    let before = ["Unable to get AMT_BootSettingData", "failed"];
    match line.as_str() {
        "SUCCESS" => Said::Done,
        l if l.contains("NOT READY") || l.contains("NOT_READY") || before.iter().any(|b| l.contains(b)) => Said::NotReady(line),
        _ => Said::No(line),
    }
}

/// Find the machine, check who it is, then log in once.
pub fn connect<'a>(target: &'a Target, tools: &'a Tools, limits: &Limits) -> Result<Link<'a>, Error> {
    let want = match (target.tls, target.fingerprint) {
        (true, None) => return Err(Error::NotPinned),
        (tls, f) => f.filter(|_| tls),
    };
    // Before looking for the machine, so that a wrong file name shows at once.
    let password = crate::hosts::read_password(&target.pass_file).map_err(Error::Local)?;
    let Some(want) = want else {
        // Without TLS there is nothing to recognise the machine by. The user
        // accepted that for this machine. The first address that answers wins.
        let mut last = Error::NotFound;
        for address in &target.addresses {
            let link = Link { target, tools, limits: *limits, address: address.clone(), password: password.clone() };
            match link.check_login() {
                Ok(()) => return Ok(link),
                Err(Error::NoAnswer(_)) => {}
                // Do not offer the password to the next address after a "no".
                Err(Error::LoginRefused) => return Err(Error::LoginRefused),
                Err(e) => last = e,
            }
        }
        return Err(last);
    };
    let address = match discover::find(&target.addresses, want, limits) {
        Search::Found(a) => a,
        Search::Nothing => return Err(Error::NotFound),
        Search::WrongCertificate { address, seen } => return Err(Error::WrongCertificate { address, seen }),
    };
    let link = Link { target, tools, limits: *limits, address, password };
    link.check_login()?;
    Ok(link)
}

impl Link<'_> {
    /// The address AMT was found at.
    pub fn address(&self) -> &str {
        &self.address
    }

    fn client(&self) -> Client<'_> {
        Client { curl: &self.tools.curl, address: &self.address, tls: self.target.tls, limit: self.limits.action }
    }

    /// Ask for something small that needs a login.
    fn check_login(&self) -> Result<(), Error> {
        self.client().get(&self.target.user, &self.password, "AMT_GeneralSettings")?;
        Ok(())
    }

    /// The address may belong to another machine by now. `meshcmd` does not
    /// look at the certificate, so we do, right before it gets the password. A
    /// short gap remains between this check and its own connection.
    fn check_certificate(&self) -> Result<(), Error> {
        let Some(want) = self.target.fingerprint.filter(|_| self.target.tls) else { return Ok(()) };
        match discover::fingerprint(&self.address, &self.limits) {
            Some(f) if f == want => Ok(()),
            Some(seen) => Err(Error::WrongCertificate { address: self.address.clone(), seen }),
            None => Err(Error::NoAnswer("connection lost".into())),
        }
    }

    /// One action of `meshcmd`.
    fn ask(&self, action: Action) -> Result<String, Error> {
        self.check_certificate()?;
        let login = Login { address: &self.address, user: &self.target.user, password: &self.password, tls: self.target.tls };
        match meshcmd::run(&self.tools.meshcmd, login, action, self.limits.action) {
            Ok(Reply::Text(t)) => Ok(t),
            // It does not say why it failed. Asking ourselves gives the real
            // reason, for example a password that was changed just now.
            Ok(Reply::Unclear) => {
                self.check_certificate()?;
                self.check_login()?;
                Err(Error::NoAnswer("meshcmd failed, but AMT is reachable".into()))
            }
            Err(Failed::TimeLimit(t)) => Err(Error::NoAnswer(format!("no answer in {} s", t.as_secs()))),
            Err(Failed::Start(m)) => Err(Error::Local(m)),
        }
    }

    pub fn power_state(&self) -> Result<Power, Error> {
        let text = self.ask(Action::Power)?;
        parse_power(&text).ok_or_else(|| unexpected(&text))
    }

    /// Settings that have to be made before the power request.
    fn prepare(&self, boot: BootDevice) -> Result<(), Error> {
        if boot == BootDevice::OnConsole {
            self.check_certificate()?;
            self.client().show_next_start_on_console(&self.target.user, &self.password)?;
        }
        Ok(())
    }

    /// Look for the machine again. Its address can change with every power
    /// change, because AMT and the system share a cable but not an address.
    pub fn find_again(&mut self) -> Result<(), Error> {
        let Some(want) = self.target.fingerprint.filter(|_| self.target.tls) else { return Ok(()) };
        match discover::find(&self.target.addresses, want, &self.limits) {
            Search::Found(a) => {
                self.address = a;
                Ok(())
            }
            Search::Nothing => Err(Error::NotFound),
            Search::WrongCertificate { address, seen } => Err(Error::WrongCertificate { address, seen }),
        }
    }

    /// Read the state until it is the wanted one or the time is over. AMT is
    /// often away for some seconds after a power change, so errors are not the
    /// end. Gives the last answer.
    fn wait_for(&mut self, want: &Power, p: &Patience, go_on: &dyn Fn() -> bool) -> Result<Power, Error> {
        let end = Instant::now() + p.confirm;
        loop {
            let seen = self.power_state();
            let last = Instant::now() >= end || !go_on();
            match &seen {
                Ok(s) if s == want => return seen,
                // A password must not be tried again and again.
                Err(Error::LoginRefused) => return seen,
                _ if last => return seen,
                Err(_) => {
                    let _ = self.find_again();
                }
                Ok(_) => {}
            }
            thread::sleep(p.look);
        }
    }

    /// Change the power state, and look whether it happened. `step` is told
    /// what is going on. `go_on` is asked before every new attempt: `false`
    /// stops there. The answer is a line for the user.
    ///
    /// The rule against doing it twice: a request is only repeated when AMT
    /// said no, or when the state shows that it did not happen.
    pub fn set_power(&mut self, a: PowerAction, boot: BootDevice, p: &Patience, step: &dyn Fn(Step), go_on: &dyn Fn() -> bool) -> Result<String, Error> {
        let goal = a.goal();
        // On and off can be seen in the state, so they can be checked after a
        // lost answer. A reset leaves the machine on, as it was before.
        let visible = matches!(a, PowerAction::On | PowerAction::Off);
        let mut try_nr = 1;
        loop {
            step(Step::Note(format!("{}: sending (try {try_nr})", a.label())));
            let said = match self.prepare(boot) {
                Ok(()) => self.ask(Action::SetPower { flag: a.flag(), boot: boot.word() }).map(|t| parse_change(&t)),
                // The power request was not sent yet. So asking again is safe,
                // also for a reset.
                Err(Error::NoAnswer(m)) => Ok(Said::NotReady(m)),
                Err(Error::Unexpected(m)) => Ok(Said::No(m)),
                Err(e) => Err(e),
            };
            let why = match said {
                Ok(Said::Done) => break,
                Ok(Said::No(m)) => return Err(Error::Refused(m)),
                Ok(Said::NotReady(m)) => m,
                // The request may have arrived although the answer did not.
                Err(Error::NoAnswer(m)) if visible => {
                    step(Step::Note(format!("{}: no answer, looking at the state", a.label())));
                    if self.wait_for(&goal, &Patience { confirm: p.gap, ..*p }, go_on)? == goal {
                        return Ok(format!("{}: done, confirmed", a.label()));
                    }
                    m
                }
                Err(Error::NoAnswer(m)) => return Err(Error::Unknown(m)),
                Err(e) => return Err(e),
            };
            if try_nr >= p.tries || !go_on() {
                return Err(Error::Refused(format!("{why} ({try_nr} tries)")));
            }
            step(Step::Note(format!("AMT did not accept it ({why}), trying again (try {} of {})", try_nr + 1, p.tries)));
            // In short pieces, so that quitting does not have to wait for it.
            let until = Instant::now() + p.gap;
            while Instant::now() < until && go_on() {
                thread::sleep(p.look.min(p.gap));
            }
            if !go_on() {
                return Err(Error::Refused(format!("{why}, stopped")));
            }
            try_nr += 1;
        }
        step(Step::Accepted(format!("{}: accepted, looking at the state", a.label())));
        thread::sleep(p.look);
        match self.wait_for(&goal, p, go_on) {
            Ok(s) if s == goal && visible => Ok(format!("{}: done, confirmed", a.label())),
            Ok(s) if s == goal => Ok(format!("{}: accepted by AMT, the machine is on", a.label())),
            Ok(s) => Err(Error::Unconfirmed(format!("the state is {s:?}"))),
            Err(e) => Err(Error::Unconfirmed(format!("{e}"))),
        }
    }

    pub fn inventory(&self) -> Result<Inventory, Error> {
        self.check_certificate()?;
        let (c, user, pw) = (self.client(), &self.target.user, &self.password);
        crate::inventory::read(&c, user, pw).map_err(Error::from)
    }

    pub fn features(&self) -> Result<Features, Error> {
        let text = self.ask(Action::Features)?;
        let f = parse_features(&text);
        if f == Features::default() { Err(unexpected(&text)) } else { Ok(f) }
    }

    /// Newest first. An empty log is not an error.
    pub fn event_log(&self) -> Result<Vec<Event>, Error> {
        Ok(parse_events(&self.ask(Action::EventLog)?))
    }

    pub fn version(&self) -> Result<Option<String>, Error> {
        Ok(self.client().version()?)
    }

    pub fn capabilities(&self) -> Result<Capabilities, Error> {
        self.check_certificate()?;
        let (c, user, pw) = (self.client(), &self.target.user, &self.password);
        let power = c.list(user, pw, "CIM_AssociatedPowerManagementService")?;
        let boot = c.get(user, pw, "AMT_BootCapabilities")?;
        Ok(Capabilities {
            power: power.iter().flatten().filter(|(k, _)| k == "AvailableRequestedPowerStates").filter_map(|(_, v)| v.parse().ok()).collect(),
            boot: boot.into_iter().filter(|(_, v)| v == "true").map(|(k, _)| k).collect(),
        })
    }
}

/// The first line of an answer is enough for a message.
fn unexpected(text: &str) -> Error {
    Error::Unexpected(text.trim().lines().next().unwrap_or("nothing").chars().take(120).collect())
}

/// Names from the list `DMTFPowerStates` in `meshcmd.js`.
fn parse_power(text: &str) -> Option<Power> {
    let state = text.lines().find_map(|l| l.trim().strip_prefix("Current power state: "))?.trim();
    Some(match state {
        "Power on" => Power::On,
        "Light sleep" | "Deep sleep" => Power::Sleep,
        "Off - Hard" | "Soft off" | "Hibernate (Off soft)" | "Off - Soft graceful" | "Off - Hard graceful" => Power::Off,
        other => Power::Other(other.to_string()),
    })
}

fn parse_features(text: &str) -> Features {
    let get = |name: &str| text.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim() == name).map(|(_, v)| v.trim().to_string());
    let on = |name| match get(name)?.as_str() {
        "Enabled" => Some(true),
        "Disabled" => Some(false),
        _ => None,
    };
    Features {
        consent: get("User Consent"),
        redirection: on("Redirection Port"),
        sol: on("Serial-over-LAN"),
        ider: on("IDE Redirection"),
        kvm: on("Remote desktop (KVM)"),
    }
}

/// Lines such as `time, source, text, severity`. The text may hold commas, so
/// it is whatever is left after taking the others from both ends.
fn parse_events(text: &str) -> Vec<Event> {
    text.lines()
        .filter(|l| l.starts_with(|c: char| c.is_ascii_digit()))
        .filter_map(|l| {
            let (time, rest) = l.split_once(", ")?;
            let (source, rest) = rest.split_once(", ")?;
            let (text, _severity) = rest.rsplit_once(", ")?;
            Some(Event { time: time.into(), source: source.into(), text: text.into() })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_words() {
        assert_eq!(parse_power(include_str!("../tests/fixtures/amtpower.txt")), Some(Power::On));
        assert_eq!(parse_power("Current power state: Soft off\n"), Some(Power::Off));
        assert_eq!(parse_power("Current power state: Main bus reset"), Some(Power::Other("Main bus reset".into())));
        assert_eq!(parse_power("Connecting..."), None);
    }

    #[test]
    fn answers_to_a_power_change() {
        assert!(matches!(parse_change("SUCCESS\n"), Said::Done));
        assert!(matches!(parse_change("NOT READY\n"), Said::NotReady(_)));
        assert!(matches!(parse_change("PUT AMT_BootSettingData failed."), Said::NotReady(_)));
        assert!(matches!(parse_change("(2) Change Boot Order returns INVALID_PARAMETER"), Said::No(_)));
        // The answer to a question must never count as a change.
        assert!(matches!(parse_change("Current power state: Power on"), Said::No(_)));
    }

    #[test]
    fn features_and_events() {
        let f = parse_features(include_str!("../tests/fixtures/amtfeatures.txt"));
        assert_eq!(f, Features { consent: Some("None".into()), redirection: Some(true), sol: Some(true), ider: Some(true), kvm: Some(true) });
        let log = include_str!("../tests/fixtures/amteventlog.txt");
        let e = parse_events(log);
        assert_eq!(e.len(), log.lines().filter(|l| !l.trim().is_empty()).count());
        assert_eq!((e[2].source.as_str(), e[2].text.as_str()), ("System board", "No video device detected."));
        assert_eq!(parse_events("2026 x, A, one, two, 3")[0].text, "one, two");
    }
}
