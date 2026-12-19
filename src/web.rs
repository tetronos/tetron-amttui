//! MeshCommander in a browser: the web page of the MeshCentral project that
//! shows what this program can not, above all the screen of the machine (KVM).
//!
//! `meshcmd MeshCommander` serves the page. Two things about it matter here:
//! - It listens on every address of this computer, and the page has no login of
//!   its own. So we choose the address: the one in a tetron network, where only
//!   its members can reach it and everything is encrypted on the way, or the one
//!   in the local network.
//! - `meshcmd` has no option for the address. It is a program with its script
//!   attached, so a private copy with one changed line is started. This is only
//!   done with a tested file. The file itself is not touched.

use crate::meshcmd::{self, Tool};
use crate::proc::{self, PrivateDir};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// First port that is tried. Not 3000, the default of `meshcmd`: many other
/// programs use that one.
pub const PORT: u16 = 3100;
/// So many ports are tried if the first one is in use.
const PORTS: u16 = 10;

/// From where the page can be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// The members of the tetron network with this name.
    Tetron(String),
    /// Every computer in the local network.
    Local,
}

/// Which place is offered first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Wish {
    /// The one that was chosen last, or else the first in the list.
    #[default]
    Last,
    /// Any tetron network, the one that was chosen last if it is there.
    Tetron,
    Local,
    /// The tetron network with this name.
    Network(String),
}

impl Wish {
    /// The text after `--web`.
    pub fn parse(s: &str) -> Option<Wish> {
        match s {
            "" => None,
            "tetron" => Some(Wish::Tetron),
            "local" => Some(Wish::Local),
            n => Some(Wish::Network(n.into())),
        }
    }

    /// The row to start with. `Err`: the network that was asked for is not
    /// there. Nothing else is chosen instead, because Enter would open the page
    /// to other people then.
    pub fn row(&self, list: &[Spot], last: Option<&Place>) -> Result<usize, String> {
        let find = |p: &dyn Fn(&Place) -> bool| list.iter().position(|s| p(&s.place));
        let again = |p: &Place| Some(p) == last;
        let tetron = |p: &Place| matches!(p, Place::Tetron(_));
        Ok(match self {
            Wish::Last => find(&again).unwrap_or(0),
            Wish::Tetron => find(&|p| tetron(p) && again(p)).or_else(|| find(&tetron)).unwrap_or(0),
            Wish::Local => find(&|p| *p == Place::Local).unwrap_or(0),
            Wish::Network(n) => find(&|p| matches!(p, Place::Tetron(x) if x == n)).ok_or_else(|| format!("the tetron network {n} is not there or not up"))?,
        })
    }
}

/// The place that was chosen last, in a small file. The name of a network
/// follows `tetron`, so one that is called `local` is no problem.
pub fn remembered(dir: &Path) -> Option<Place> {
    let text = std::fs::read_to_string(dir.join(LAST)).ok()?;
    match text.trim_end_matches('\n') {
        "local" => Some(Place::Local),
        t => Some(Place::Tetron(t.strip_prefix("tetron ").filter(|n| !n.is_empty())?.into())),
    }
}

pub fn remember(dir: &Path, place: &Place) -> std::io::Result<()> {
    let text = match place {
        Place::Local => "local\n".into(),
        Place::Tetron(n) => format!("tetron {n}\n"),
    };
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::write(dir.join(LAST), text)
}

const LAST: &str = "last-web-place";

/// A place with our own address there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spot {
    pub place: Place,
    pub ip: Ipv4Addr,
}

/// Where the page can be offered: tetron networks first, then the local network
/// that leads to `machine`.
pub fn spots(machine: &str) -> Vec<Spot> {
    let status = proc::run(Command::new("tetron").args(["--json", "status"]), b"", Duration::from_secs(2));
    let mut list = status.map(|o| tetron_spots(&o.out)).unwrap_or_default();
    // The address must be there right now, or nothing could listen on it.
    list.retain(|s| TcpListener::bind((s.ip, 0)).is_ok());
    // "Connecting" UDP sends nothing, it only asks the system for the way.
    let way = || -> std::io::Result<IpAddr> {
        let s = UdpSocket::bind("0.0.0.0:0")?;
        s.connect((machine, 9))?;
        Ok(s.local_addr()?.ip())
    };
    if let Ok(IpAddr::V4(ip)) = way()
        && !list.iter().any(|s| s.ip == ip)
    {
        list.push(Spot { place: Place::Local, ip });
    }
    list
}

/// Our address in each network, out of `tetron --json status`. The members are
/// listed with other names for their values (`ip`, not `my_ip`).
fn tetron_spots(json: &str) -> Vec<Spot> {
    let value = |text: &str, key: &str| -> Option<String> {
        let rest = text.split_once(&format!("\"{key}\""))?.1.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
        Some(rest.split_once('"')?.0.to_string())
    };
    let spot = |part: &str| Some(Spot { ip: value(&format!("\"my_ip\"{part}"), "my_ip")?.parse().ok()?, place: Place::Tetron(value(part, "network")?) });
    json.split("\"my_ip\"").skip(1).filter_map(spot).collect()
}

/// The page address for one machine. It asks for the password there. It is not
/// put in here, because addresses end up in histories and process lists.
pub fn url(at: SocketAddr, machine: &str, user: &str, tls: bool) -> String {
    let safe = |s: &str| s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._".contains(&b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect::<String>();
    // kvm=1: go to the screen of the machine at once.
    format!("http://{at}/?host={}&user={}&tls={}&kvm=1", safe(machine), safe(user), u8::from(tls))
}

/// MeshCommander while it runs. Dropping it ends it.
pub struct Web {
    pub spot: Spot,
    pub port: u16,
    /// It could not be limited to one address.
    pub everywhere: bool,
    child: Child,
    _dir: PrivateDir,
}

impl Web {
    pub fn start(tool: &Tool, spot: Spot, first_port: u16) -> Result<Web, String> {
        let port = (first_port..first_port.saturating_add(PORTS))
            .find(|p| TcpListener::bind((spot.ip, *p)).is_ok())
            .ok_or_else(|| format!("no free port from {first_port} on at {}", spot.ip))?;
        let dir = PrivateDir::new().map_err(|e| e.to_string())?;
        let own = meshcmd::only_at(tool, spot.ip)?;
        let everywhere = own.is_none();
        if everywhere && spot.place != Place::Local {
            return Err("this meshcmd is not the tested version and can not be limited to tetron. Choose the local network".into());
        }
        let path = match own {
            Some(bytes) => {
                let p = dir.write("meshcmd", &bytes).map_err(|e| e.to_string())?;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
                p
            }
            None => tool.path.clone(),
        };
        let mut c = Command::new(&path);
        c.args(["MeshCommander", "--localport", &port.to_string()]).current_dir(dir.path());
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
        // It must not go on alone if this program is killed.
        unsafe {
            c.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let end = Instant::now() + Duration::from_secs(8);
        let child = loop {
            match c.spawn() {
                // Another thread was starting a program while the copy was
                // written, and that one still has the file open for a moment.
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
                r => break r.map_err(|e| format!("{}: {e}", path.display()))?,
            }
        };
        let mut web = Web { spot, port, everywhere, child, _dir: dir };
        while TcpStream::connect_timeout(&web.at(), Duration::from_millis(200)).is_err() {
            if !web.alive() || Instant::now() > end {
                return Err("MeshCommander did not start".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(web)
    }

    pub fn at(&self) -> SocketAddr {
        SocketAddr::from((self.spot.ip, self.port))
    }

    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        // It holds nothing that has to be finished.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_addresses_out_of_the_status_of_tetron() {
        let json = r#"{"active": true, "networks": [{"active": true, "my_hostname": "a", "my_ip": "10.77.0.5", "my_ipv6": "248::1", "network": "home", "peers": [{"hostname": "b", "ip": "10.77.0.6"}]},
            {"my_ip": "10.78.0.2", "network": "work", "peers": []}]}"#;
        let spot = |ip: [u8; 4], n: &str| Spot { ip: ip.into(), place: Place::Tetron(n.into()) };
        assert_eq!(tetron_spots(json), [spot([10, 77, 0, 5], "home"), spot([10, 78, 0, 2], "work")]);
        assert!(tetron_spots("").is_empty() && tetron_spots("{\"networks\": []}").is_empty());
    }

    #[test]
    fn the_right_place_is_offered_first() {
        let t = |n: &str| Place::Tetron(n.into());
        let list: Vec<Spot> = [t("home"), t("work"), Place::Local].into_iter().map(|place| Spot { place, ip: [127, 0, 0, 1].into() }).collect();
        let row = |w: &str, last: Option<Place>| Wish::parse(w).unwrap_or_default().row(&list, last.as_ref());
        assert_eq!([row("", None), row("", Some(t("work"))), row("", Some(Place::Local)), row("", Some(t("gone")))], [Ok(0), Ok(1), Ok(2), Ok(0)]);
        assert_eq!([row("tetron", Some(t("work"))), row("tetron", Some(Place::Local)), row("local", Some(t("work"))), row("work", None)], [Ok(1), Ok(0), Ok(2), Ok(1)]);
        assert!(row("wrok", Some(t("work"))).unwrap_err().contains("wrok"));
        // Without tetron only the local network is left.
        assert_eq!(Wish::Tetron.row(&list[2..], None), Ok(0));
    }

    #[test]
    fn the_last_place_comes_back() {
        let dir = PrivateDir::new().unwrap();
        let state = dir.path().join("a/b");
        assert_eq!(remembered(&state), None);
        for p in [Place::Local, Place::Tetron("my net".into()), Place::Tetron("local".into())] {
            remember(&state, &p).unwrap();
            assert_eq!(remembered(&state), Some(p));
        }
        std::fs::write(state.join(LAST), "nonsense\n").unwrap();
        assert_eq!(remembered(&state), None);
    }

    #[test]
    fn the_address_holds_no_tricks() {
        let at = SocketAddr::from(([10, 77, 0, 5], 3100));
        assert_eq!(url(at, "192.0.2.10", "admin", true), "http://10.77.0.5:3100/?host=192.0.2.10&user=admin&tls=1&kvm=1");
        assert_eq!(url(at, "a", "x&pass=1 ü", false), "http://10.77.0.5:3100/?host=a&user=x%26pass%3D1%20%C3%BC&tls=0&kvm=1");
    }
}
