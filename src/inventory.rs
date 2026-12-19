//! The hardware of a machine, as AMT saw it at the last start.
//!
//! Which class holds which value was found by comparing with the web page built
//! into AMT. Some places are surprising: the full name of the processor is in
//! `CIM_Chip`, the model of a disk in `CIM_PhysicalPackage`.

use crate::wsman::{Client, Error, Field, value};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    pub maker: String,
    pub model: String,
    pub serial: String,
    pub board: String,
    pub bios: String,
    pub bios_date: String,
    pub cpu: String,
    /// One line for each memory module. Empty slots are not listed by AMT.
    pub memory: Vec<String>,
    pub disks: Vec<String>,
    /// Hardware address of the network port AMT uses, lower case with colons.
    pub mac: String,
}

/// A value without the spaces that some makers fill it up with.
fn text(f: &[Field], name: &str) -> String {
    value(f, name).unwrap_or_default().trim().to_string()
}

fn number(f: &[Field], name: &str) -> u64 {
    value(f, name).and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

/// Parts that are not empty, with two spaces between them.
fn join(parts: &[String]) -> String {
    parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join("  ")
}

/// Numbers from the SMBIOS standard, table "Memory Device: Type"
/// (https://www.dmtf.org/standards/smbios). Others are left out.
fn memory_type(n: u64) -> &'static str {
    match n {
        24 => "DDR3",
        26 => "DDR4",
        29 => "LPDDR3",
        30 => "LPDDR4",
        34 => "DDR5",
        35 => "LPDDR5",
        _ => "",
    }
}

fn memory_line(m: &[Field]) -> String {
    let mhz = number(m, "ConfiguredMemoryClockSpeed");
    join(&[
        format!("{} GB", number(m, "Capacity") >> 30),
        memory_type(number(m, "MemoryType")).into(),
        if mhz > 0 { format!("{mhz} MHz") } else { String::new() },
        join(&[text(m, "Manufacturer"), text(m, "PartNumber")]),
    ])
}

/// Read everything. One question after the other, because AMT is slow and
/// does not like several connections at once.
pub fn read(c: &Client, user: &str, pw: &str) -> Result<Inventory, Error> {
    let packages = c.list(user, pw, "CIM_PhysicalPackage")?;
    let bios = c.get(user, pw, "CIM_BIOSElement")?;
    let chips = c.list(user, pw, "CIM_Chip")?;
    let memory = c.list(user, pw, "CIM_PhysicalMemory")?;
    let media = c.list(user, pw, "CIM_MediaAccessDevice")?;
    let ports = c.list(user, pw, "AMT_EthernetPortSettings")?;

    // Package types: 3 chassis, 9 board, 15 disk.
    let kind = |n: &'static str| packages.iter().filter(move |p| value(p, "PackageType") == Some(n));
    let chassis = kind("3").next().cloned().unwrap_or_default();
    let board = kind("9").next().cloned().unwrap_or_default();
    // The size of a disk is in another class, in the same order. Its unit is
    // 1000 bytes.
    let disks = kind("15")
        .enumerate()
        .map(|(i, d)| {
            let gb = media.get(i).map_or(0, |m| number(m, "MaxMediaSize") / 1_000_000);
            join(&[if gb > 0 { format!("{gb} GB") } else { String::new() }, text(d, "Model")])
        })
        .collect();
    Ok(Inventory {
        maker: text(&chassis, "Manufacturer"),
        model: text(&chassis, "Model"),
        serial: text(&chassis, "SerialNumber"),
        board: text(&board, "Model"),
        bios: text(&bios, "Version"),
        // `2023-04-17T00:00:00Z`: the time of day says nothing.
        bios_date: text(&bios, "Datetime").chars().take(10).collect(),
        cpu: chips.iter().find(|c| value(c, "Tag").is_some_and(|t| t.starts_with("CPU"))).map(|c| text(c, "Version")).unwrap_or_default(),
        memory: memory.iter().map(|m| memory_line(m)).collect(),
        disks,
        mac: ports.iter().map(|p| text(p, "MACAddress").to_lowercase().replace('-', ":")).find(|m| !m.is_empty() && m != "00:00:00:00:00:00").unwrap_or_default(),
    })
}

/// The address of the operating system, if this computer talked to it lately.
///
/// AMT does not tell it. But both use the same network port, so in the table of
/// neighbours of this computer the same hardware address has another address.
pub fn os_address(neighbours: &str, mac: &str, amt: &str) -> Option<String> {
    neighbours.lines().skip(1).find_map(|l| {
        // Columns: address, type, flags, hardware address, mask, device.
        let f: Vec<&str> = l.split_whitespace().collect();
        (f.len() > 3 && !mac.is_empty() && f[3].eq_ignore_ascii_case(mac) && f[0] != amt && f[2] != "0x0").then(|| f[0].to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn from_recorded_replies() {
        let curl = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-curl.sh");
        let c = Client { curl, address: "192.0.2.1", tls: true, limit: Duration::from_secs(5) };
        let i = read(&c, "admin", "s3cret\"\\Pw").unwrap();
        assert_eq!((i.maker.as_str(), i.model.as_str(), i.serial.as_str(), i.board.as_str()), ("Intel(R) Client Systems", "NUC13L3Hv5", "SERIAL3", "NUC13L3Bv5"));
        assert_eq!((i.bios.as_str(), i.bios_date.as_str()), ("L3RPLV57.0027.2023.0417.2233", "2023-04-17"));
        assert_eq!(i.cpu, "13th Gen Intel(R) Core(TM) i5-1350P");
        assert_eq!(i.memory, ["16 GB  DDR4  3200 MHz  Crucial Technology  CT16G4SFRA32A.M16FE"]);
        assert_eq!(i.disks, ["1000 GB  KINGSTON SNV2S1000G"]);
        assert_eq!(i.mac, "02:00:00:00:00:01");
    }

    #[test]
    fn neighbour_with_the_same_hardware_address() {
        let t = "IP address HW type Flags HW address Mask Device\n192.0.2.199 0x1 0x2 02:00:00:00:00:01 * eth0\n192.0.2.7 0x1 0x0 02:00:00:00:00:01 * eth0\n192.0.2.198 0x1 0x2 02:00:00:00:00:01 * eth0\n";
        assert_eq!(os_address(t, "02:00:00:00:00:01", "192.0.2.199"), Some("192.0.2.198".into()));
        assert_eq!(os_address(t, "", "192.0.2.199"), None);
    }
}
