//! The list of machines: a TOML file of the user.
//!
//! It holds no passwords, only the path of each password file. It must still
//! be mode 0600, because addresses and user names are worth protecting, and
//! because whoever can edit it decides where passwords are sent.
//!
//! ```toml
//! [[host]]
//! name = "nuc1"
//! address = "192.0.2.199"        # or several: ["192.0.2.199", "192.0.2.198"]
//! user = "admin"                 # optional, admin if missing
//! pass_file = "~/.amt-pass"      # mode 0600, password in the first line
//! fingerprint = "23:40:95:..."   # SHA-256 of the AMT certificate
//! # tls = false                  # only for old machines without TLS
//! ```
//!
//! Started from the same file in tetron-bmctui.

use crate::amt::Target;
use crate::discover::Fingerprint;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

/// Keys a host entry may have. Anything else is an error, so that a typing
/// error is not silently ignored and a `password = ...` line is noticed.
const KEYS: [&str; 6] = ["name", "address", "user", "pass_file", "fingerprint", "tls"];

/// `~/.config/tetron-amttui/hosts.toml`, or below `XDG_CONFIG_HOME` if set.
pub fn default_path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("tetron-amttui").join("hosts.toml"))
}

/// Replace a leading `~/` with the home folder. The shell does not do this for
/// text inside a file.
pub fn expand_home(p: &str) -> String {
    match (p.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{home}/{rest}"),
        _ => p.to_string(),
    }
}

/// Read a file that only its owner can access. The check is made on the open
/// file, so it can not be exchanged between the check and the reading.
fn read_private(path: &str) -> Result<String, String> {
    let fail = |e: std::io::Error| format!("{path}: {e}");
    let mut file = std::fs::File::open(path).map_err(fail)?;
    if file.metadata().map_err(fail)?.mode() & 0o077 != 0 {
        return Err(format!("{path}: must not be accessible by group or others (chmod 600)"));
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(fail)?;
    Ok(text)
}

/// The first line of a password file. Messages never quote the content.
pub fn read_password(path: &str) -> Result<String, String> {
    let text = read_private(path)?;
    let line = text.lines().next().unwrap_or_default();
    if line.is_empty() || line.chars().any(char::is_control) {
        return Err(format!("{path}: the first line must be the password"));
    }
    Ok(line.to_string())
}

/// Turn the text of the list into machines. Password files are not touched.
pub fn parse(text: &str) -> Result<Vec<Target>, String> {
    let doc: DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
    if let Some((k, _)) = doc.iter().find(|(k, _)| *k != "host") {
        return Err(format!("unknown key {k} (machines are [[host]] entries)"));
    }
    let mut out: Vec<Target> = vec![];
    let list = match doc.get("host") {
        // An empty list is fine: the first machine is added from the program.
        None => return Ok(out),
        Some(h) => h.as_array_of_tables().ok_or("machines must be [[host]] entries")?,
    };
    for (i, t) in list.iter().enumerate() {
        let target = entry(t).map_err(|e| format!("host {}: {e}", i + 1))?;
        if out.iter().any(|o| o.name == target.name) {
            return Err(format!("host {}: the name {} is used twice", i + 1, target.name));
        }
        out.push(target);
    }
    Ok(out)
}

/// One `[[host]]` entry.
fn entry(t: &Table) -> Result<Target, String> {
    if let Some((k, _)) = t.iter().find(|(k, _)| !KEYS.contains(k)) {
        return Err(format!("unknown key {k} (passwords do not belong in this file, use pass_file)"));
    }
    let text = |key: &str| -> Result<Option<String>, String> {
        t.get(key).map(|v| v.as_str().map(str::to_string).ok_or(format!("{key} must be text"))).transpose()
    };
    let need = |key: &str| text(key)?.ok_or(format!("{key} is missing"));

    let (name, user) = (need("name")?, text("user")?.unwrap_or_else(|| "admin".into()));
    for (key, v) in [("name", &name), ("user", &user)] {
        if v.is_empty() || !v.chars().all(|c| c.is_ascii_graphic()) {
            return Err(format!("{key} must be printable ASCII without spaces"));
        }
    }
    // curl takes user and password as one text with a colon between them.
    if user.contains(':') {
        return Err("user must not contain a colon".into());
    }

    let addresses: Vec<String> = match t.get("address").ok_or("address is missing")? {
        Item::Value(toml_edit::Value::Array(a)) => a.iter().map(|v| v.as_str().map(str::to_string)).collect::<Option<_>>(),
        other => other.as_str().map(|s| vec![s.to_string()]),
    }
    .ok_or("address must be text, or a list of texts")?;
    // An address ends up in arguments and in a web address. Only letters that
    // a name or an IPv4 address has are allowed, and no leading `-`, which
    // could be taken for an option.
    let fine = |a: &String| !a.is_empty() && !a.starts_with('-') && a.chars().all(|c| c.is_ascii_alphanumeric() || ".-".contains(c));
    if addresses.is_empty() || !addresses.iter().all(fine) {
        return Err("address must be a host name or an IPv4 address".into());
    }

    let fingerprint = match text("fingerprint")? {
        Some(s) => Some(Fingerprint::parse(&s).ok_or("fingerprint must be a SHA-256 value, 64 hex digits")?),
        None => None,
    };
    let tls = match t.get("tls") {
        Some(v) => v.as_bool().ok_or("tls must be true or false")?,
        None => true,
    };
    // Both together would look like a protection that is not there.
    if !tls && fingerprint.is_some() {
        return Err("a fingerprint has no use with tls = false, remove one of them".into());
    }
    let pass_file = expand_home(&need("pass_file")?);
    if pass_file.is_empty() || pass_file.chars().any(char::is_control) {
        return Err("pass_file must be a path".into());
    }
    Ok(Target { name, addresses, user, pass_file, fingerprint, tls })
}

/// Read the list. Password files are checked when a machine is used, so one
/// missing file does not lock the user out of all other machines.
pub fn load(path: &Path) -> Result<Vec<Target>, String> {
    let shown = path.display().to_string();
    parse(&read_private(&shown)?).map_err(|e| format!("{shown}: {e}"))
}

/// Replace `path` with `text` in one step, mode 0600, so that a failure can
/// not leave half a list.
fn replace_private(path: &Path, text: &str) -> std::io::Result<()> {
    // Through a symbolic link, so that the link itself stays.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let temp = path.with_extension(format!("new-{}", std::process::id()));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
    let result = file.write_all(text.as_bytes()).and_then(|()| file.sync_all()).and_then(|()| std::fs::rename(&temp, &path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Change the list: read it, let `edit` work on it, check the whole result,
/// then write it. Comments and layout stay. Nothing is written on an error.
fn change(path: &Path, edit: impl FnOnce(&mut DocumentMut) -> Result<(), String>) -> Result<(), String> {
    let shown = path.display().to_string();
    let old = if path.exists() { read_private(&shown)? } else { String::new() };
    parse(&old).map_err(|e| format!("{shown}: {e}"))?;
    let mut doc: DocumentMut = old.parse().map_err(|e| format!("{shown}: {e}"))?;
    edit(&mut doc)?;
    let new = doc.to_string();
    parse(&new)?;
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    replace_private(path, &new).map_err(|e| format!("{shown}: {e}"))
}

/// Write the values of a machine into its entry. A value that did not change is
/// left alone, so that a comment behind it stays.
fn fill(e: &mut Table, t: &Target) {
    let old = entry(e).ok();
    let mut put = |key: &str, same: bool, v: Option<Item>| match v {
        _ if same && e.contains_key(key) => {}
        Some(v) => e[key] = v,
        None => {
            e.remove(key);
        }
    };
    let same = |f: fn(&Target, &Target) -> bool| old.as_ref().is_some_and(|o| f(o, t));
    put("name", same(|a, b| a.name == b.name), Some(value(&t.name)));
    let address = match t.addresses.as_slice() {
        [one] => value(one),
        all => value(all.iter().collect::<toml_edit::Array>()),
    };
    put("address", same(|a, b| a.addresses == b.addresses), Some(address));
    put("user", same(|a, b| a.user == b.user), Some(value(&t.user)));
    put("pass_file", same(|a, b| a.pass_file == expand_home(&b.pass_file)), Some(value(&t.pass_file)));
    put("fingerprint", same(|a, b| a.fingerprint == b.fingerprint), t.fingerprint.map(|f| value(f.to_string())));
    put("tls", same(|a, b| a.tls == b.tls), (!t.tls).then(|| value(false)));
}

/// Find the entry of a machine, with its position.
fn position(list: &ArrayOfTables, name: &str) -> Result<usize, String> {
    list.iter().position(|e| e.get("name").and_then(Item::as_str) == Some(name)).ok_or(format!("no machine named {name}"))
}

/// Change the entry of the machine that was called `old_name`.
pub fn update(path: &Path, old_name: &str, t: &Target) -> Result<(), String> {
    read_password(&expand_home(&t.pass_file))?;
    change(path, |doc| {
        let list = doc.get_mut("host").and_then(Item::as_array_of_tables_mut).ok_or("the list is empty")?;
        let at = position(list, old_name)?;
        fill(list.get_mut(at).expect("the position was just found"), t);
        Ok(())
    })
}

/// Take a machine out of the list. Nothing on the machine changes, and its
/// password file stays.
pub fn remove(path: &Path, name: &str) -> Result<(), String> {
    change(path, |doc| {
        let list = doc.get_mut("host").and_then(Item::as_array_of_tables_mut).ok_or("the list is empty")?;
        let at = position(list, name)?;
        list.remove(at);
        Ok(())
    })
}

/// Save a typed password in a new private file in `dir` and give its path. A
/// file that exists is never written to.
pub fn new_password_file(dir: &Path, name: &str, password: &str) -> Result<PathBuf, String> {
    if password.is_empty() || password.chars().any(char::is_control) {
        return Err("the password must not be empty or hold control characters".into());
    }
    let fail = |e: std::io::Error| format!("password file in {}: {e}", dir.display());
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(fail)?;
    // The name of the machine must not be able to leave the folder.
    let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "-_".contains(c) { c } else { '_' }).collect();
    for i in 0..100 {
        let path = dir.join(if i == 0 { format!("{safe}.pw") } else { format!("{safe}-{i}.pw") });
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(mut file) => {
                return match writeln!(file, "{password}") {
                    Ok(()) => Ok(path),
                    Err(e) => {
                        let _ = std::fs::remove_file(&path);
                        Err(fail(e))
                    }
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(fail(e)),
        }
    }
    Err(format!("too many password files for {safe} in {}", dir.display()))
}

/// Check one machine with the same rules as for the list.
pub fn check(t: &Target) -> Result<(), String> {
    let mut e = Table::new();
    fill(&mut e, t);
    entry(&e).map(|_| ())
}

/// Add a machine to the end of the list. The list is created if needed.
pub fn add(path: &Path, t: &Target) -> Result<(), String> {
    // Check the password file now: a mistake is easiest to correct here.
    read_password(&expand_home(&t.pass_file))?;
    change(path, |doc| {
        let mut e = Table::new();
        fill(&mut e, t);
        doc.entry("host").or_insert(Item::ArrayOfTables(ArrayOfTables::new())).as_array_of_tables_mut().ok_or("no [[host]] list")?.push(e);
        Ok(())
    })
}

/// Save the certificate the user accepted for a machine.
pub fn set_fingerprint(path: &Path, name: &str, f: Fingerprint) -> Result<(), String> {
    change(path, |doc| {
        let list = doc.get_mut("host").and_then(Item::as_array_of_tables_mut).ok_or("the list is empty")?;
        let at = position(list, name)?;
        list.get_mut(at).expect("the position was just found")["fingerprint"] = value(f.to_string());
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::PrivateDir;

    const ONE: &str = "# my machines\n[[host]]\nname = \"nuc1\" # desk\naddress = [\"192.0.2.199\", \"nuc1.example\"]\npass_file = \"/p\"\n";

    #[test]
    fn a_good_list() {
        let t = &parse(ONE).unwrap()[0];
        assert_eq!((t.addresses.len(), t.user.as_str(), t.tls, t.fingerprint), (2, "admin", true, None));
        assert_eq!(parse("").unwrap(), []);
    }

    #[test]
    fn bad_entries_are_refused() {
        let with = |line: &str| parse(&format!("{ONE}{line}\n")).unwrap_err();
        assert!(with("password = \"x\"").contains("do not belong"));
        assert!(with("fingerprint = \"12:34\"").contains("SHA-256"));
        assert!(with("user = \"a:b\"").contains("colon"));
        assert!(with("tls = \"no\"").contains("true or false"));
        assert!(with(&format!("tls = false\nfingerprint = \"{}\"", "ab".repeat(32))).contains("no use"));
        assert!(with(ONE).contains("twice"));
        for a in ["\"-x\"", "\"a b\"", "\"a/b\"", "\"a:1\"", "[]", "3"] {
            assert!(parse(&format!("[[host]]\nname = \"n\"\npass_file = \"/p\"\naddress = {a}")).is_err(), "{a}");
        }
        assert!(parse("hosts = 1").is_err());
        assert!(parse("host = [{name = \"n\"}]").is_err());
    }

    #[test]
    fn add_then_accept_a_certificate() {
        let d = PrivateDir::new().unwrap();
        let pass = d.write("pw", b"secret\nnot this line\n").unwrap().display().to_string();
        assert_eq!(read_password(&pass).unwrap(), "secret");
        // A folder that does not exist yet, as on the first start.
        let list = d.path().join("new/hosts.toml");
        let mut t = parse(ONE).unwrap().remove(0);
        t.pass_file = pass;
        add(&list, &t).unwrap();
        assert!(add(&list, &t).unwrap_err().contains("twice"));
        let f = Fingerprint::parse(&"ab".repeat(32)).unwrap();
        set_fingerprint(&list, "nuc1", f).unwrap();
        t.fingerprint = Some(f);
        assert_eq!(load(&list).unwrap(), [t]);
        assert!(set_fingerprint(&list, "other", f).is_err());
        assert_eq!(std::fs::metadata(&list).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn edit_and_remove() {
        let d = PrivateDir::new().unwrap();
        let pass = new_password_file(&d.path().join("pw"), "../a b", "p w").unwrap();
        assert_eq!((pass.parent().unwrap(), read_password(pass.to_str().unwrap()).unwrap().as_str()), (d.path().join("pw").as_path(), "p w"));
        // A second one does not overwrite the first.
        assert_ne!(new_password_file(&d.path().join("pw"), "../a b", "x").unwrap(), pass);
        let text = ONE.replace("/p\"", &format!("{}\" # kept", pass.display()));
        let list = d.write("hosts.toml", text.as_bytes()).unwrap();
        let mut t = load(&list).unwrap().remove(0);
        (t.name, t.addresses, t.tls) = ("other".into(), vec!["192.0.2.5".into()], false);
        update(&list, "nuc1", &t).unwrap();
        assert_eq!(load(&list).unwrap(), [t.clone()]);
        let now = std::fs::read_to_string(&list).unwrap();
        assert!(now.contains("# my machines") && now.contains("# kept"), "{now}");
        // Back to TLS takes the line out again.
        t.tls = true;
        update(&list, "other", &t).unwrap();
        assert!(!std::fs::read_to_string(&list).unwrap().contains("tls"));
        assert!(update(&list, "nuc1", &t).is_err() && remove(&list, "nuc1").is_err());
        remove(&list, "other").unwrap();
        assert_eq!(load(&list).unwrap(), []);
        assert!(pass.exists());
    }

    #[test]
    fn comments_stay_and_open_files_are_refused() {
        let d = PrivateDir::new().unwrap();
        let list = d.write("hosts.toml", ONE.as_bytes()).unwrap();
        set_fingerprint(&list, "nuc1", Fingerprint::parse(&"ab".repeat(32)).unwrap()).unwrap();
        let text = std::fs::read_to_string(&list).unwrap();
        assert!(text.starts_with("# my machines\n") && text.contains("# desk"), "{text}");
        std::fs::set_permissions(&list, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        assert!(load(&list).unwrap_err().contains("chmod 600"));
    }
}
