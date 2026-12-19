//! Where is the AMT of a machine now, and is it really that machine?
//!
//! The address of AMT can change: it is on DHCP, and AMT can have another
//! address than the operating system on the same cable. The certificate of AMT
//! stays. So a machine is recognised by the SHA-256 fingerprint of its
//! certificate, and an address is only a place to look.

use crate::proc;
use crate::wsman;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::process::Command;
use std::thread;
use std::time::Duration;

/// SHA-256 of a certificate.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    /// Reads 64 hex digits, with or without colons.
    pub fn parse(s: &str) -> Option<Fingerprint> {
        let hex: Vec<u8> = s.trim().chars().filter(|c| *c != ':').map(|c| c.to_digit(16).map(|d| d as u8)).collect::<Option<_>>()?;
        let bytes: Vec<u8> = hex.chunks(2).map(|p| if p.len() == 2 { p[0] << 4 | p[1] } else { 0 }).collect();
        (hex.len() == 64).then(|| Fingerprint(bytes.try_into().expect("64 digits are 32 bytes")))
    }
}

/// The usual form with colons, as `openssl` prints it.
impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, b) in self.0.iter().enumerate() {
            write!(f, "{}{b:02X}", if i == 0 { "" } else { ":" })?;
        }
        Ok(())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}

/// Time limits. The defaults fit a machine on the same network, also on Wi-Fi.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Until a port answers.
    pub connect: Duration,
    /// For the TLS handshake. AMT is slow at it.
    pub tls: Duration,
    /// Wait between the two checks of an address, see `find`.
    pub settle: Duration,
    /// For one question to AMT. While the machine is off, the whole event log
    /// took 16 s on the test machine.
    pub action: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        let s = Duration::from_secs;
        Limits { connect: s(3), tls: s(8), settle: s(3), action: s(40) }
    }
}

/// Does this port accept a connection? Tries every address of a name.
pub fn port_open(address: &str, port: u16, limit: Duration) -> bool {
    let Ok(all) = (address, port).to_socket_addrs() else { return false };
    all.into_iter().any(|a: SocketAddr| TcpStream::connect_timeout(&a, limit).is_ok())
}

/// The fingerprint of the certificate that AMT shows at this address. `None`
/// if nothing answers there. No login is sent.
pub fn fingerprint(address: &str, limits: &Limits) -> Option<Fingerprint> {
    let port = wsman::port(true);
    // `openssl` has no limit for connecting, and a quick "nobody there" is the
    // common case while looking for a machine.
    if !port_open(address, port, limits.connect) {
        return None;
    }
    // `-legacy_server_connect`: see OPENSSL_CONF in wsman.rs.
    let hello = proc::run(
        Command::new("openssl").args(["s_client", "-legacy_server_connect", "-connect", &format!("{address}:{port}")]),
        b"",
        limits.tls,
    )
    .ok()?;
    // The output holds the certificate as text. The second call reads it.
    let print = proc::run(Command::new("openssl").args(["x509", "-noout", "-fingerprint", "-sha256"]), hello.out.as_bytes(), limits.tls).ok()?;
    Fingerprint::parse(print.out.trim().split_once('=')?.1)
}

/// What looking for a machine gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Search {
    Found(String),
    /// Nothing answered, or it did not stay.
    Nothing,
    /// Something answered, but it is another machine, or this one got a new
    /// certificate. The password must not be sent to it.
    WrongCertificate { address: String, seen: Fingerprint },
}

/// Look for the machine with this certificate at the addresses it may have.
pub fn find(addresses: &[String], want: Fingerprint, limits: &Limits) -> Search {
    // Ask all at once: a dead address must not delay a good one.
    let seen: Vec<Option<Fingerprint>> = thread::scope(|s| {
        let jobs: Vec<_> = addresses.iter().map(|a| s.spawn(move || fingerprint(a, limits))).collect();
        jobs.into_iter().map(|j| j.join().ok().flatten()).collect()
    });
    let mut wrong = None;
    for (address, seen) in addresses.iter().zip(seen) {
        match seen {
            Some(f) if f == want => {
                // While a machine starts, AMT can answer at one address and
                // move to the other a moment later. So look twice.
                thread::sleep(limits.settle);
                if fingerprint(address, limits) == Some(want) {
                    return Search::Found(address.clone());
                }
            }
            Some(f) => wrong = wrong.or(Some((address, f))),
            None => {}
        }
    }
    wrong.map_or(Search::Nothing, |(a, seen)| Search::WrongCertificate { address: a.clone(), seen })
}

/// An AMT machine on the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub address: String,
    /// `None` for a machine without TLS.
    pub certificate: Option<Fingerprint>,
    /// Version from its own greeting, `None` if it did not name itself.
    pub version: Option<String>,
}

/// Largest network to scan: 1024 addresses (/22). A larger one is most likely
/// a typing error, and asking all of it looks like an attack.
const PREFIX_MIN: u32 = 22;
/// Addresses asked at the same time.
const AT_ONCE: usize = 256;

/// All usable addresses of a network such as `192.0.2.0/24`.
pub fn addresses(network: &str) -> Result<Vec<Ipv4Addr>, String> {
    let bad = || format!("{network}: expected a network such as 192.0.2.0/24");
    let (ip, bits) = network.split_once('/').ok_or_else(bad)?;
    let (ip, bits): (Ipv4Addr, u32) = (ip.parse().map_err(|_| bad())?, bits.parse().map_err(|_| bad())?);
    if !(PREFIX_MIN..=32).contains(&bits) {
        return Err(format!("{network}: the network must be /{PREFIX_MIN} to /32"));
    }
    let size = 1u32 << (32 - bits);
    let first = u32::from(ip) & !(size - 1);
    // The first and the last address are not machines, except in tiny networks.
    let edge = u32::from(size > 2);
    Ok((edge..size - edge).map(|i| Ipv4Addr::from(first + i)).collect())
}

/// Ask every address of one network whether it is AMT. No login is sent. Only
/// to be called when the user asks for it.
pub fn scan(network: &str, curl: &str, limits: &Limits) -> Result<Vec<Found>, String> {
    let all = addresses(network)?;
    let mut found = vec![];
    for group in all.chunks(AT_ONCE) {
        let hits: Vec<Option<Found>> = thread::scope(|s| {
            let jobs: Vec<_> = group.iter().map(|ip| s.spawn(move || identify(&ip.to_string(), curl, limits))).collect();
            jobs.into_iter().map(|j| j.join().ok().flatten()).collect()
        });
        found.extend(hits.into_iter().flatten());
    }
    Ok(found)
}

/// Is there AMT at one address, and which? No login is sent. TLS first: where
/// both are open, it is better.
pub fn identify(address: &str, curl: &str, limits: &Limits) -> Option<Found> {
    let address = address.to_string();
    let version = |tls| wsman::Client { curl, address: &address, tls, limit: limits.action }.version().ok().flatten();
    if let Some(f) = fingerprint(&address, limits) {
        return Some(Found { version: version(true), certificate: Some(f), address });
    }
    if port_open(&address, wsman::port(false), limits.connect) {
        // Without a certificate, the greeting is the only sign that it is AMT.
        let v = version(false)?;
        return Some(Found { version: Some(v), certificate: None, address });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_text() {
        let f = Fingerprint::parse(&"aB".repeat(32)).unwrap();
        assert_eq!(f.to_string(), ["AB"; 32].join(":"));
        assert_eq!(Fingerprint::parse(&f.to_string()), Some(f));
        for bad in ["", "ab", &"ab".repeat(33), &"zz".repeat(32), &"é".repeat(64)] {
            assert_eq!(Fingerprint::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn network_addresses() {
        let a = addresses("192.0.2.77/24").unwrap();
        assert_eq!((a.len(), a[0].to_string(), a[253].to_string()), (254, "192.0.2.1".into(), "192.0.2.254".into()));
        assert_eq!(addresses("192.0.2.7/32").unwrap().len(), 1);
        for bad in ["192.0.2.0", "192.0.2.0/8", "192.0.2.0/33", "x/24"] {
            assert!(addresses(bad).is_err(), "{bad}");
        }
    }
}
