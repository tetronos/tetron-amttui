//! What an AMT machine is, and what it says about itself.
//!
//! Every question goes through a `Link`. A `Link` only exists after the
//! certificate and the login were checked. So the password can not reach the
//! wrong machine, and a wrong password is tried once and not again for every
//! question. AMT counts failed logins and reports an attack after some.

use crate::discover::{self, Fingerprint, Limits, Search};
use crate::meshcmd::{self, Action, Login, Reply, Tool};
use crate::proc::Failed;
use crate::wsman::{self, Client};
use std::fmt;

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
            power: power.iter().filter(|(k, _)| k == "AvailableRequestedPowerStates").filter_map(|(_, v)| v.parse().ok()).collect(),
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
