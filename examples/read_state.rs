//! Check the engine against a real machine. A tool for developers, not part of
//! the program. It only reads.
//!
//!     cargo run --example read_state -- HOSTS_FILE MESHCMD [NETWORK]
//!
//! With a NETWORK such as 192.0.2.0/24 it scans first, and looks for machines
//! of the list that are no longer at their known address.

use std::path::Path;
use std::time::Instant;
use tetron_amttui::{amt, discover, hosts, meshcmd};

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [list, tool, network @ ..] = args.as_slice() else { return Err("usage: read_state HOSTS_FILE MESHCMD [NETWORK]".into()) };
    let tools = amt::Tools { meshcmd: meshcmd::locate(Some(Path::new(tool)))?, curl: "curl".into() };
    let limits = discover::Limits::default();
    println!("meshcmd: {}", meshcmd::tested_version(&tools.meshcmd)?.unwrap_or("NOT a tested version"));

    let mut targets = hosts::load(Path::new(list))?;
    if let [network] = network {
        let t = Instant::now();
        let found = discover::scan(network, &tools.curl, &limits)?;
        println!("scan of {network}, {:.1} s:", t.elapsed().as_secs_f32());
        for f in found {
            println!("  {} version {:?} certificate {:?}", f.address, f.version, f.certificate);
            for m in targets.iter_mut().filter(|m| m.fingerprint.is_some() && m.fingerprint == f.certificate) {
                if !m.addresses.contains(&f.address) {
                    println!("  -> {} moved here from {:?}", m.name, m.addresses);
                    m.addresses.insert(0, f.address.clone());
                }
            }
        }
    }
    for target in &targets {
        let t = Instant::now();
        // Every answer with the time since the start, errors included.
        let show = |what: &str, text: String| println!("  {:5.1} s  {what}: {text}", t.elapsed().as_secs_f32());
        println!("{}:", target.name);
        match amt::connect(target, &tools, &limits) {
            Err(e) => show("error", e.to_string()),
            Ok(link) => {
                show("found at", link.address().into());
                show("power", format!("{:?}", link.power_state()));
                show("version", format!("{:?}", link.version()));
                show("features", format!("{:?}", link.features()));
                show("can do", format!("{:?}", link.capabilities()));
                show("events", link.event_log().map_or_else(|e| e.to_string(), |l| format!("{}, newest: {:?}", l.len(), l.first())));
            }
        }
    }
    Ok(())
}
