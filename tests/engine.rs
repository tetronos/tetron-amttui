//! The engine from the outside, without hardware. `openssl s_server` plays the
//! TLS side of AMT with a real certificate, on addresses 127.x.y.z of this
//! computer. The questions after that go to fake-curl.sh and fake-meshcmd.sh.
//! Each test uses its own 127.x network, because the tests run side by side.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tetron_amttui::amt::{self, Error, Power, Target, Tools};
use tetron_amttui::discover::{self, Fingerprint, Limits};
use tetron_amttui::{meshcmd, proc::PrivateDir};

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
    let file = dir.write(&format!("pw-{}", password.len()), password.as_bytes()).unwrap();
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
