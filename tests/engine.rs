//! The engine from the outside, without hardware. `openssl s_server` plays the
//! TLS side of AMT with a real certificate, on addresses 127.x.y.z of this
//! computer. The questions after that go to fake-curl.sh and fake-meshcmd.sh.
//! Each test uses its own 127.x network, because the tests run side by side.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tetron_amttui::amt::{self, BootDevice, Error, Patience, Power, PowerAction, Step, Target, Tools};
use tetron_amttui::discover::{self, Fingerprint, Limits};
use tetron_amttui::console::{self, Console};
use tetron_amttui::machine::{self, Command as Ask, News, Settings, State};
use tetron_amttui::{media, meshcmd, proc::PrivateDir};

/// A TLS server that goes away with the test.
struct Amt(Child);

impl Drop for Amt {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn limits() -> Limits {
    let ms = Duration::from_millis;
    Limits { connect: ms(500), tls: ms(5000), settle: ms(50), action: ms(5000) }
}

/// Make a certificate and key with this name in `dir`.
fn certificate(dir: &Path, name: &str) {
    let ok = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-days", "2", "-subj", "/CN=test"])
        .args(["-keyout", &format!("{name}.key"), "-out", &format!("{name}.crt")])
        .current_dir(dir)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(ok.success());
}

/// Show that certificate at an address, and wait until it answers.
fn serve(dir: &Path, name: &str, address: &str) -> (Amt, Fingerprint) {
    let child = Command::new("openssl")
        .args(["s_server", "-quiet", "-accept", &format!("{address}:16993"), "-cert", &format!("{name}.crt"), "-key", &format!("{name}.key")])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let server = Amt(child);
    let start = Instant::now();
    loop {
        if let Some(f) = discover::fingerprint(address, &limits()) {
            return (server, f);
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no test server at {address}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn tools() -> Tools {
    let here = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
    Tools { meshcmd: meshcmd::locate(Some(Path::new(&format!("{here}/fake-meshcmd.sh")))).unwrap(), curl: format!("{here}/fake-curl.sh") }
}

fn target(dir: &PrivateDir, addresses: &[&str], fingerprint: Option<Fingerprint>, password: &str) -> Target {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let file = dir.write(&format!("pw-{}", COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)), password.as_bytes()).unwrap();
    Target {
        name: "t".into(),
        addresses: addresses.iter().map(|s| s.to_string()).collect(),
        user: "admin".into(),
        pass_file: file.display().to_string(),
        fingerprint,
        tls: true,
    }
}

const GOOD: &str = "s3cret\"\\Pw";

#[test]
fn follows_the_certificate_to_another_address() {
    let d = PrivateDir::new().unwrap();
    certificate(d.path(), "a");
    let (first, want) = serve(d.path(), "a", "127.11.0.2");
    let t = target(&d, &["127.11.0.2", "127.11.0.3"], Some(want), GOOD);
    let tools = tools();
    let link = amt::connect(&t, &tools, &limits()).unwrap();
    assert_eq!(link.address(), "127.11.0.2");
    assert_eq!(link.power_state(), Ok(Power::On));
    assert_eq!(link.version(), Ok(Some("16.1.25.2124".into())));
    assert_eq!(link.capabilities().unwrap().power, [10, 8, 5, 11]);
    assert!(link.event_log().unwrap().len() > 10);

    // It moves. The old link says so, a new one finds the new address.
    drop(first);
    assert!(matches!(link.power_state(), Err(Error::NoAnswer(_))));
    let (_second, _) = serve(d.path(), "a", "127.11.0.3");
    assert_eq!(amt::connect(&t, &tools, &limits()).unwrap().address(), "127.11.0.3");

    // With only the old address in the list, a scan finds it by certificate.
    let found = discover::scan("127.11.0.0/29", &tools.curl, &limits()).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].address.as_str(), found[0].certificate), ("127.11.0.3", Some(want)));
}

#[test]
fn no_password_for_the_wrong_machine() {
    let d = PrivateDir::new().unwrap();
    certificate(d.path(), "a");
    certificate(d.path(), "b");
    let (_other, seen) = serve(d.path(), "b", "127.12.0.2");
    let want = Fingerprint::parse(&"ab".repeat(32)).unwrap();
    let tools = tools();
    let t = target(&d, &["127.12.0.2"], Some(want), GOOD);
    assert_eq!(amt::connect(&t, &tools, &limits()).err(), Some(Error::WrongCertificate { address: "127.12.0.2".into(), seen }));
    // The right machine is found even if the wrong one is listed first.
    let (_right, want) = serve(d.path(), "a", "127.12.0.3");
    let both = Target { addresses: vec!["127.12.0.2".into(), "127.12.0.3".into()], fingerprint: Some(want), ..t.clone() };
    let link = amt::connect(&both, &tools, &limits()).unwrap();
    assert_eq!(link.address(), "127.12.0.3");
    // Another machine takes the address while we are connected.
    drop(_right);
    let (_thief, _) = serve(d.path(), "b", "127.12.0.3");
    assert!(matches!(link.power_state(), Err(Error::WrongCertificate { .. })));
    assert!(matches!(link.capabilities(), Err(Error::WrongCertificate { .. })));
    // Nothing was accepted yet.
    assert_eq!(amt::connect(&Target { fingerprint: None, ..t }, &tools, &limits()).err(), Some(Error::NotPinned));
}

#[test]
fn says_why_it_failed() {
    let d = PrivateDir::new().unwrap();
    certificate(d.path(), "a");
    let (_server, want) = serve(d.path(), "a", "127.13.0.2");
    let tools = tools();
    let wrong = target(&d, &["127.13.0.2"], Some(want), "wrong");
    assert_eq!(amt::connect(&wrong, &tools, &limits()).err(), Some(Error::LoginRefused));
    let away = target(&d, &["127.13.0.9"], Some(want), GOOD);
    assert_eq!(amt::connect(&away, &tools, &limits()).err(), Some(Error::NotFound));
    let no_file = Target { pass_file: "/no/such/file".into(), ..away };
    assert!(matches!(amt::connect(&no_file, &tools, &limits()), Err(Error::Local(_))));
}

#[test]
fn a_machine_without_tls_needs_no_certificate() {
    let d = PrivateDir::new().unwrap();
    let t = Target { tls: false, ..target(&d, &["away.example", "192.0.2.1"], None, GOOD) };
    let tools = tools();
    let link = amt::connect(&t, &tools, &limits()).unwrap();
    assert_eq!((link.address(), link.power_state()), ("192.0.2.1", Ok(Power::On)));
}

// ----- power changes ----------------------------------------------------------

/// A copy of the fakes with a machine that remembers its power state.
struct Lab {
    dir: PrivateDir,
    tools: Tools,
}

impl Lab {
    fn new(state: &str, mood: &str) -> Lab {
        let dir = PrivateDir::new().unwrap();
        let from = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
        // With `cp`, not from here: while this process has the copy open for
        // writing, a test next to it can start a program, which inherits the
        // open file, and then Linux refuses to run the script.
        let ok = std::process::Command::new("cp").args([format!("{from}/fake-meshcmd.sh"), format!("{from}/fake-curl.sh")]).arg(dir.path()).status().unwrap();
        assert!(ok.success());
        std::os::unix::fs::symlink(format!("{from}/fixtures"), dir.path().join("fixtures")).unwrap();
        std::fs::write(dir.path().join("state"), state).unwrap();
        std::fs::write(dir.path().join("mood"), mood).unwrap();
        let tools = Tools { meshcmd: meshcmd::locate(Some(&dir.path().join("fake-meshcmd.sh"))).unwrap(), curl: dir.path().join("fake-curl.sh").display().to_string() };
        Lab { dir, tools }
    }

    /// Without TLS, so that no server is needed.
    fn target(&self) -> Target {
        Target { tls: false, ..target(&self.dir, &["192.0.2.1"], None, GOOD) }
    }

    fn requests(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("requests")).unwrap_or_default().lines().map(str::to_string).collect()
    }

    fn change(&self, a: PowerAction, boot: BootDevice) -> Result<String, Error> {
        let t = self.target();
        let mut link = amt::connect(&t, &self.tools, &limits()).unwrap();
        link.set_power(a, boot, &patience(), &|_: Step| {}, &|| true)
    }
}

fn patience() -> Patience {
    let ms = Duration::from_millis;
    Patience { tries: 4, gap: ms(150), confirm: ms(300), look: ms(20) }
}

#[test]
fn power_change_is_confirmed_by_the_state() {
    let lab = Lab::new("on", "");
    assert!(lab.change(PowerAction::Off, BootDevice::Normal).unwrap().contains("confirmed"));
    assert!(lab.change(PowerAction::On, BootDevice::Network).unwrap().contains("confirmed"));
    assert!(lab.change(PowerAction::Reset, BootDevice::BiosSetup).unwrap().contains("accepted by AMT"));
    assert_eq!(lab.requests(), ["--poweroff", "--poweron --bootdevice pxe", "--reset --bootdevice bios"]);
    // The boot menu on the console: settings first, then a reset without a device.
    let lab = Lab::new("on", "");
    assert!(lab.change(PowerAction::Reset, BootDevice::OnConsole).is_ok());
    assert_eq!(lab.requests(), ["ChangeBootOrder", "transfer/Put", "SetBootConfigRole", "--reset"]);
}

#[test]
fn a_refused_change_is_repeated_but_not_for_ever() {
    let lab = Lab::new("on", "notready 2");
    assert!(lab.change(PowerAction::Cycle, BootDevice::Normal).is_ok());
    assert_eq!(lab.requests().len(), 3);
    let lab = Lab::new("on", "never");
    assert!(matches!(lab.change(PowerAction::Off, BootDevice::Normal), Err(Error::Refused(m)) if m.contains("NOT READY")));
    assert_eq!(lab.requests().len(), 4);
}

#[test]
fn a_lost_answer_never_causes_a_second_reset() {
    // It happened, but the answer was lost. Off can be seen in the state.
    let lab = Lab::new("on", "lost");
    assert!(lab.change(PowerAction::Off, BootDevice::Normal).unwrap().contains("confirmed"));
    assert_eq!(lab.requests().len(), 1);
    // A reset can not be seen, so the user has to look. It is not repeated.
    let lab = Lab::new("on", "lost");
    assert!(matches!(lab.change(PowerAction::Reset, BootDevice::Normal), Err(Error::Unknown(_))));
    assert_eq!(lab.requests().len(), 1);
    // It did not happen: the state shows it, so it is safe to ask again.
    let lab = Lab::new("on", "deaf");
    assert!(lab.change(PowerAction::Off, BootDevice::Normal).is_err());
    assert_eq!(lab.requests().len(), 4);
}

/// A worker with its news in a channel.
fn worker(lab: &Lab, t: Target, audit: Option<PathBuf>) -> (machine::Handle, std::sync::mpsc::Receiver<News>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let ms = Duration::from_millis;
    let s = Settings { limits: limits(), patience: patience(), refresh: ms(100), fresh: ms(2000), retry: (ms(50), ms(200)), media: media::Settings { retry: ms(50), ..media::Settings::default() }, audit_dir: audit };
    (machine::start(t, lab.tools.clone(), s, move |n| drop(tx.send(n))), rx)
}

/// Skip news until `pick` finds what it wants.
fn until<T>(rx: &std::sync::mpsc::Receiver<News>, pick: impl Fn(News) -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(x) = pick(rx.recv_timeout(end.saturating_duration_since(Instant::now())).expect("news in time")) {
            return x;
        }
    }
}

fn result(n: News) -> Option<Result<String, String>> {
    if let News::Result(r) = n { Some(r) } else { None }
}

#[test]
fn worker_reads_changes_and_records() {
    let lab = Lab::new("on", "");
    let log = lab.dir.path().join("audit");
    let (h, rx) = worker(&lab, lab.target(), Some(log.clone()));
    let inventory = until(&rx, |n| if let News::Inventory(i) = n { Some(i) } else { None });
    assert_eq!(inventory.model, "NUC13L3Hv5");
    let power = |asked| Ask::Power { action: PowerAction::Off, boot: BootDevice::Normal, asked };
    // Asked for too long ago: the user may have looked at an old state.
    h.send(power(Instant::now() - Duration::from_secs(5)));
    assert!(until(&rx, result).unwrap_err().contains("too long"));
    assert!(lab.requests().is_empty());
    h.send(power(Instant::now()));
    assert!(until(&rx, result).is_ok());
    // It looks at the state by itself after that.
    until(&rx, |n| matches!(n, News::Power(Power::Off)).then_some(()));
    // Someone else turns it on. What can be requested is read again then.
    std::fs::write(lab.dir.path().join("state"), "on").unwrap();
    until(&rx, |n| matches!(n, News::Power(Power::On)).then_some(()));
    until(&rx, |n| matches!(n, News::Capabilities(_)).then_some(()));
    let text = std::fs::read_to_string(log.join("audit.log")).unwrap();
    assert!(text.lines().count() == 2 && text.contains("run Power off") && text.contains("done Power off"), "{text}");
    h.stop();
    let t = Instant::now();
    while !h.finished() {
        assert!(t.elapsed() < Duration::from_secs(6), "the worker does not end");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn no_record_means_no_change() {
    let lab = Lab::new("on", "");
    let (h, rx) = worker(&lab, lab.target(), Some("/proc/no/such/place".into()));
    until(&rx, |n| matches!(n, News::State(State::Ready)).then_some(()));
    h.send(Ask::Power { action: PowerAction::Off, boot: BootDevice::Normal, asked: Instant::now() });
    assert!(until(&rx, result).unwrap_err().contains("audit log"));
    assert!(lab.requests().is_empty());
}

#[test]
fn worker_finds_a_lost_machine_again() {
    let lab = Lab::new("on", "");
    certificate(lab.dir.path(), "a");
    let (server, want) = serve(lab.dir.path(), "a", "127.14.0.2");
    let t = target(&lab.dir, &["127.14.0.2", "127.14.0.3"], Some(want), GOOD);
    let (h, rx) = worker(&lab, t, None);
    until(&rx, |n| matches!(n, News::State(State::Ready)).then_some(()));
    drop(server);
    until(&rx, |n| matches!(n, News::State(State::Lost { .. })).then_some(()));
    // While it is away, a power change is refused and not kept for later.
    h.send(Ask::Power { action: PowerAction::Off, boot: BootDevice::Normal, asked: Instant::now() });
    assert!(until(&rx, result).unwrap_err().contains("away"));
    let (_server, _) = serve(lab.dir.path(), "a", "127.14.0.3");
    assert_eq!(until(&rx, |n| if let News::Address(a) = n { Some(a) } else { None }), "127.14.0.3");
    until(&rx, |n| matches!(n, News::Power(Power::On)).then_some(()));
    assert!(lab.requests().is_empty());
}

#[test]
fn worker_does_not_repeat_a_wrong_password() {
    let lab = Lab::new("on", "");
    let (_h, rx) = worker(&lab, Target { tls: false, ..target(&lab.dir, &["192.0.2.1"], None, "wrong") }, None);
    until(&rx, |n| matches!(n, News::State(State::Stopped(Error::LoginRefused))).then_some(()));
    assert!(rx.recv_timeout(Duration::from_millis(600)).is_err(), "it must wait for the user");
}

// ----- console ----------------------------------------------------------------

fn console(lab: &Lab, t: Target, change: impl Fn(&mut console::Settings)) -> Console {
    let ms = Duration::from_millis;
    let mut s = console::Settings { retry: (ms(30), ms(100)), open: ms(400), silent: ms(1000), ..console::Settings::default() };
    change(&mut s);
    Console::open(t, lab.tools.clone(), limits(), s)
}

/// With TLS, so that no real AMT port is needed on this computer.
fn console_lab(address: &str) -> (Lab, Amt, Target) {
    let lab = Lab::new("on", "");
    certificate(lab.dir.path(), "a");
    let (server, want) = serve(lab.dir.path(), "a", address);
    let t = target(&lab.dir, &[address], Some(want), GOOD);
    (lab, server, t)
}

fn shows(c: &Console, text: &str) {
    let t = Instant::now();
    while !c.text().join("\n").contains(text) {
        assert!(t.elapsed() < Duration::from_secs(10), "no {text:?} in {:?}, {:?}", c.text(), c.state());
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn reaches(c: &Console, what: &str, ok: impl Fn(&console::State) -> bool) {
    let t = Instant::now();
    while !ok(&c.state()) {
        assert!(t.elapsed() < Duration::from_secs(10), "not {what}: {:?}", c.state());
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn ends(c: &Console) {
    c.stop();
    let t = Instant::now();
    while !c.finished() {
        assert!(t.elapsed() < Duration::from_secs(5), "the console does not end");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn console_types_and_opens_again_after_a_loss() {
    let (lab, _server, t) = console_lab("127.16.0.2");
    let c = console(&lab, t, |_| {});
    shows(&c, "testbox login:");
    // The messages of meshcmd are not shown, and Ctrl-C reaches the machine.
    assert!(!c.text().join("").contains("Connect") && c.text()[0].starts_with("testbox"), "{:?}", c.text());
    c.send(b"ro\x03ot\r".to_vec());
    shows(&c, "ro^Cot^M");
    std::thread::sleep(Duration::from_millis(600));
    std::fs::write(lab.dir.path().join("drop"), "").unwrap();
    shows(&c, "--- connection lost");
    assert!(!c.text().join("").contains("Disconnected"), "{:?}", c.text());
    shows(&c, "--- open again");
    // The old text stays.
    shows(&c, "ro^Cot^M");
    ends(&c);
    assert_eq!(lab.requests(), ["console open", "console dropped", "console open", "console closed"]);
}

#[test]
fn console_that_is_busy_or_stuck() {
    let (lab, _server, t) = console_lab("127.17.0.2");
    let f = |n: &str| lab.dir.path().join(n);
    std::fs::write(f("busy"), "").unwrap();
    let c = console(&lab, t, |_| {});
    reaches(&c, "waiting", |s| matches!(s, console::State::Waiting { why, tries: 2.. } if why.contains("only one")));
    // Nothing typed meanwhile may arrive later.
    c.send(b"reboot\r".to_vec());
    std::fs::write(f("stuck"), "").unwrap();
    reaches(&c, "no answer", |s| matches!(s, console::State::Waiting { why, .. } if why == "no answer"));
    std::fs::remove_file(f("stuck")).unwrap();
    std::fs::remove_file(f("busy")).unwrap();
    shows(&c, "testbox login:");
    std::thread::sleep(Duration::from_millis(100));
    assert!(!c.text().join("").contains("reboot"));
    ends(&c);
}

#[test]
fn console_pauses_for_a_power_change() {
    let (lab, _server, t) = console_lab("127.18.0.2");
    let c = console(&lab, t, |_| {});
    shows(&c, "testbox login:");
    c.pause(true);
    reaches(&c, "paused", |s| *s == console::State::Paused);
    assert_eq!(lab.requests(), ["console open", "console closed"]);
    c.pause(false);
    shows(&c, "--- open again");
    ends(&c);
}

#[test]
fn console_needs_the_right_machine_and_user() {
    let (lab, _server, t) = console_lab("127.19.0.2");
    let other = Fingerprint::parse(&"ab".repeat(32)).unwrap();
    let c = console(&lab, Target { fingerprint: Some(other), ..t.clone() }, |_| {});
    reaches(&c, "refused", |s| matches!(s, console::State::Waiting { why, .. } if why.contains("password not sent")));
    ends(&c);
    let c = console(&lab, Target { user: "operator".into(), ..t }, |_| {});
    reaches(&c, "failed", |s| matches!(s, console::State::Failed(why) if why.contains("only for the AMT user admin")));
    assert!(lab.requests().is_empty());
}

// ----- boot media -------------------------------------------------------------

/// A worker with a machine over TLS, and an image to start from.
fn media_lab(address: &str, state: &str) -> (Lab, Amt, Target, media::Image) {
    let (lab, server, t) = console_lab(address);
    std::fs::write(lab.dir.path().join("state"), state).unwrap();
    let file = lab.dir.write("test.iso", "0123456789abcde\n".repeat(20_000).as_bytes()).unwrap();
    (lab, server, t, media::check(&file).unwrap())
}

fn start_image(image: &media::Image) -> Ask {
    Ask::Image { image: image.clone(), second: None, asked: Instant::now() }
}

fn medium(n: News) -> Option<std::sync::Arc<media::Media>> {
    if let News::Media(m) = n { Some(m) } else { None }
}

fn gone(m: &media::Media) {
    m.detach();
    let t = Instant::now();
    while !m.finished() {
        assert!(t.elapsed() < Duration::from_secs(5), "the image is not detached");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn starts_from_an_image_in_the_right_order() {
    let (lab, _server, t, image) = media_lab("127.20.0.2", "on");
    let log = lab.dir.path().join("audit");
    let (h, rx) = worker(&lab, t, Some(log.clone()));
    h.send(start_image(&image));
    let m = until(&rx, medium);
    assert_eq!(until(&rx, result), Ok("started from test.iso".into()));
    // Off, then the image with a blank floppy, then on from the virtual CD.
    assert_eq!(lab.requests(), ["--poweroff", "media test.iso 1474560", "--poweron --bootdevice ider-cdrom"]);
    // What was read can be seen.
    let t0 = Instant::now();
    while m.progress().place == 0 || m.progress().last.is_none() {
        assert!(t0.elapsed() < Duration::from_secs(8), "{:?}", m.progress());
        std::thread::sleep(Duration::from_millis(50));
    }
    // A lost connection: it is attached again, the machine is left alone.
    std::fs::write(lab.dir.path().join("drop_media"), "").unwrap();
    while m.losses() == 0 || !matches!(m.state(), media::State::Attached { .. }) {
        assert!(t0.elapsed() < Duration::from_secs(16), "{:?}", m.state());
        std::thread::sleep(Duration::from_millis(5));
    }
    // It survives the end of the worker, and ends when it is told to.
    h.stop();
    assert!(!m.finished());
    gone(&m);
    assert_eq!(lab.requests()[3..], ["media closed", "media test.iso 1474560", "media closed"]);
    let text = std::fs::read_to_string(log.join("audit.log")).unwrap();
    assert!(text.contains("run Start from an image") && text.contains("done Start from an image"), "{text}");
}

#[test]
fn an_image_that_can_not_be_attached() {
    let (lab, _server, t, image) = media_lab("127.21.0.2", "off");
    std::fs::write(lab.dir.path().join("busy_media"), "").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let ms = Duration::from_millis;
    let s = Settings {
        limits: limits(),
        patience: patience(),
        media: media::Settings { open: ms(200), retry: ms(50), ..media::Settings::default() },
        audit_dir: Some(lab.dir.path().join("audit")),
        ..Settings::default()
    };
    let h = machine::start(t, lab.tools.clone(), s, move |n| drop(tx.send(n)));
    h.send(start_image(&image));
    let m = until(&rx, medium);
    assert!(until(&rx, result).unwrap_err().contains("could not be attached"));
    // It was off, so it was not turned off, and it was never turned on.
    gone(&m);
    assert!(lab.requests().iter().all(|r| r == "media closed"), "{:?}", lab.requests());
}

#[test]
fn a_start_that_is_refused_detaches_the_image() {
    let (lab, _server, t, image) = media_lab("127.22.0.2", "off");
    std::fs::write(lab.dir.path().join("mood"), "never").unwrap();
    let (h, rx) = worker(&lab, t, Some(lab.dir.path().join("audit")));
    h.send(start_image(&image));
    let m = until(&rx, medium);
    assert!(until(&rx, result).unwrap_err().contains("the image was detached"));
    gone(&m);
    assert!(!lab.requests().contains(&"--reset".to_string()));
}
