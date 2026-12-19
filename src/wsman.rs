//! Direct read-only questions to AMT in its own language, WS-Management (XML
//! over HTTP), sent with `curl`.
//!
//! `meshcmd` covers most of what we need. This is for the rest: whether the
//! login works (it can not tell a wrong password from a dead connection), the
//! AMT version, and what the machine supports.
//!
//! Classes and their fields: https://software.intel.com/sites/manageability/AMT_Implementation_and_Reference_Guide/

use crate::proc::{self, Failed, PrivateDir};
use std::process::Command;
use std::time::Duration;

/// AMT answers with an old form of TLS renegotiation that OpenSSL 3 refuses.
/// This setting file allows it. It is given to our own `curl` only.
const OPENSSL_CONF: &str = "openssl_conf = c\n[c]\nssl_conf = s\n[s]\nsystem_default = d\n[d]\nOptions = UnsafeLegacyServerConnect\n";

/// Most rounds for one list. AMT often gives a single entry in each, although
/// it is asked for 99.
const PULLS_MAX: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// HTTP 401: the user name or the password is wrong.
    LoginRefused,
    /// No connection, or it broke.
    NoAnswer(String),
    /// AMT answered with something else than the requested data.
    Refused(String),
    /// A problem on this computer, for example `curl` is missing.
    Local(String),
}

/// How to reach one machine. `curl` is a path so that tests can use a fake.
#[derive(Clone, Copy)]
pub struct Client<'a> {
    pub curl: &'a str,
    pub address: &'a str,
    pub tls: bool,
    pub limit: Duration,
}

/// Port for the questions, with and without TLS.
pub fn port(tls: bool) -> u16 {
    if tls { 16993 } else { 16992 }
}

/// Text as a value in a `curl` setting file.
fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"))
}

/// The address of a class. The first letters tell which list it is from.
fn resource(class: &str) -> String {
    let base = match class.split('_').next() {
        Some("CIM") => "http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2",
        Some("IPS") => "http://intel.com/wbem/wscim/1/ips-schema/1",
        _ => "http://intel.com/wbem/wscim/1/amt-schema/1",
    };
    format!("{base}/{class}")
}

const TRANSFER_GET: &str = "http://schemas.xmlsoap.org/ws/2004/09/transfer/Get";
const ENUMERATE: &str = "http://schemas.xmlsoap.org/ws/2004/09/enumeration/Enumerate";
const PULL: &str = "http://schemas.xmlsoap.org/ws/2004/09/enumeration/Pull";

fn envelope(action: &str, class: &str, body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><Envelope xmlns=\"http://www.w3.org/2003/05/soap-envelope\" \
         xmlns:a=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" xmlns:w=\"http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd\" \
         xmlns:n=\"http://schemas.xmlsoap.org/ws/2004/09/enumeration\"><Header><a:Action>{action}</a:Action><a:To>/wsman</a:To>\
         <w:ResourceURI>{}</w:ResourceURI><a:MessageID>1</a:MessageID><a:ReplyTo><a:Address>\
         http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</a:Address></a:ReplyTo></Header><Body>{body}</Body></Envelope>",
        resource(class)
    )
}

impl Client<'_> {
    /// Start `curl` with extra settings. Gives the HTTP code and the output.
    fn request(&self, settings: &str) -> Result<(u16, String), Error> {
        let local = |e: std::io::Error| Error::Local(format!("private folder: {e}"));
        let dir = PrivateDir::new().map_err(local)?;
        let conf = dir.write("openssl.cnf", OPENSSL_CONF.as_bytes()).map_err(local)?;
        let scheme = if self.tls { "https" } else { "http" };
        // All settings go through standard input, because arguments are visible
        // in `ps`. `insecure`: no authority signs AMT certificates. Our own
        // check of the fingerprint (discover.rs) takes the place of that.
        let all = format!(
            "silent\nshow-error\ninsecure\nnoproxy = \"*\"\nurl = \"{scheme}://{}:{}/wsman\"\n\
             write-out = \"\\n%{{http_code}}\"\n{settings}",
            self.address,
            port(self.tls)
        );
        // -q: without the settings file of the user, which could log traffic
        // or change the target. It only works as the first argument.
        let o = proc::run(Command::new(self.curl).args(["-q", "-K", "-"]).env("OPENSSL_CONF", conf), all.as_bytes(), self.limit)
            .map_err(|e| match e {
                Failed::Start(m) => Error::Local(m),
                Failed::TimeLimit(t) => Error::NoAnswer(format!("no answer in {} s", t.as_secs())),
            })?;
        if o.code != Some(0) {
            return Err(Error::NoAnswer(o.err.trim().to_string()));
        }
        let (body, code) = o.out.rsplit_once('\n').unwrap_or(("", &o.out));
        Ok((code.trim().parse().unwrap_or(0), body.to_string()))
    }

    /// The AMT version, such as `16.1.25.2124`, or `None` if the other side is
    /// not AMT. AMT names itself in every answer, so no login is needed.
    pub fn version(&self) -> Result<Option<String>, Error> {
        let (_, head) = self.request("request = \"POST\"\ndump-header = \"-\"\noutput = \"/dev/null\"\n")?;
        Ok(head.lines().find_map(|l| {
            let (key, value) = l.split_once(':')?;
            let v = value.trim().strip_prefix("Intel(R) Active Management Technology ")?;
            (key.eq_ignore_ascii_case("server") && v.chars().all(|c| c.is_ascii_digit() || c == '.')).then(|| v.to_string())
        }))
    }

    fn post(&self, user: &str, password: &str, body: &str) -> Result<String, Error> {
        let settings = format!(
            "digest\nuser = {}\nheader = \"Content-Type: application/soap+xml;charset=UTF-8\"\ndata-binary = {}\n",
            quoted(&format!("{user}:{password}")),
            quoted(body)
        );
        match self.request(&settings)? {
            (200, text) => Ok(text),
            (401, _) => Err(Error::LoginRefused),
            (code, _) => Err(Error::Refused(format!("HTTP {code}"))),
        }
    }

    /// Read a class that exists once.
    pub fn get(&self, user: &str, password: &str, class: &str) -> Result<Vec<Field>, Error> {
        Ok(fields(&self.post(user, password, &envelope(TRANSFER_GET, class, ""))?))
    }

    /// Read all entries of a class, each with its own fields. AMT gives a ticket first (Enumerate), and
    /// then the entries in portions for that ticket (Pull).
    pub fn list(&self, user: &str, password: &str, class: &str) -> Result<Vec<Vec<Field>>, Error> {
        let mut reply = self.post(user, password, &envelope(ENUMERATE, class, "<n:Enumerate/>"))?;
        let mut all = vec![];
        for _ in 0..PULLS_MAX {
            let Some(ticket) = value(&fields(&reply), "EnumerationContext").map(str::to_string) else {
                return Err(Error::Refused(format!("{class}: the list has no end mark")));
            };
            let body = format!("<n:Pull><n:EnumerationContext>{}</n:EnumerationContext><n:MaxElements>99</n:MaxElements></n:Pull>", escape(&ticket));
            reply = self.post(user, password, &envelope(PULL, class, &body))?;
            all.extend(items(&reply));
            if reply.contains("EndOfSequence") {
                return Ok(all);
            }
        }
        Err(Error::Refused(format!("{class}: the list is too long")))
    }
}

/// Name and value of one XML element without children.
pub type Field = (String, String);

/// The first value with this name.
pub fn value<'a>(all: &'a [Field], name: &str) -> Option<&'a str> {
    all.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

/// The elements with text in the body of a reply, in order, without their name
/// prefix. AMT replies are flat, so this is enough and no XML library is needed.
pub fn fields(xml: &str) -> Vec<Field> {
    let body = xml.find(":Body>").map_or(xml, |at| &xml[at + 6..]);
    let mut out = vec![];
    // Every piece after a `<` starts with a tag name. An element with text is a
    // piece `name attributes>text`, directly followed by a piece `/name>`.
    let parts: Vec<&str> = body.split('<').collect();
    for pair in parts.windows(2) {
        let (Some((open, text)), Some(close)) = (pair[0].split_once('>'), pair[1].strip_prefix('/')) else { continue };
        let name = open.split_whitespace().next().unwrap_or_default();
        if !name.starts_with('/') && close.strip_prefix(name).is_some_and(|r| r.starts_with('>')) {
            out.push((name.rsplit(':').next().unwrap_or(name).to_string(), unescape(text)));
        }
    }
    out
}

/// The entries of a list: the elements directly inside `Items`.
fn items(xml: &str) -> Vec<Vec<Field>> {
    // `:Items>` ends the opening and the closing tag, so every second piece
    // between them is the inside.
    xml.split(":Items>").skip(1).step_by(2).flat_map(entries).collect()
}

fn entries(mut rest: &str) -> Vec<Vec<Field>> {
    let mut out = vec![];
    // Each entry runs from its opening tag to the closing tag of that name. The
    // first thing that is not an opening tag is the end.
    while let Some(open) = rest.trim_start().strip_prefix('<').filter(|o| !o.starts_with('/')) {
        let name = open.split(['>', ' ']).next().unwrap_or_default();
        let close = format!("</{name}>");
        let Some(end) = open.find(&close) else { break };
        out.push(fields(&open[..end]));
        rest = &open[end + close.len()..];
    }
    out
}

/// `&amp;` comes last here and first in `escape`, or text like `&amp;lt;` would
/// be changed twice.
fn unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask<'a>(address: &'a str) -> Client<'a> {
        let curl = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-curl.sh");
        Client { curl, address, tls: true, limit: Duration::from_secs(5) }
    }

    #[test]
    fn reads_fields_from_a_recorded_reply() {
        let f = fields(include_str!("../tests/fixtures/CIM_AssociatedPowerManagementService.xml"));
        let states: Vec<_> = f.iter().filter(|(k, _)| k == "AvailableRequestedPowerStates").map(|(_, v)| v.as_str()).collect();
        assert_eq!(states, ["10", "8", "5", "11"]);
        assert_eq!(value(&f, "PowerState"), Some("2"));
        assert_eq!(fields("<a:x>1 &amp;lt; 2</a:x><b/><c> </c><d>cut"), [("x".into(), "1 &lt; 2".into()), ("c".into(), " ".into())]);
    }

    #[test]
    fn entries_of_a_list_stay_apart() {
        let i = items("<a:Body><g:Items><h:A><h:x>1</h:x></h:A><h:B z=\"1\"><h:x>2</h:x><h:y></h:y></h:B></g:Items><g:End/></a:Body>");
        assert_eq!(i.len(), 2);
        assert_eq!((value(&i[0], "x"), value(&i[1], "x"), value(&i[1], "y")), (Some("1"), Some("2"), Some("")));
        assert!(items("<g:Items></g:Items>").is_empty());
    }

    #[test]
    fn login_version_and_list() {
        // The fake knows one good password and checks its own arguments.
        let good = "s3cret\"\\Pw";
        assert!(ask("192.0.2.1").get("admin", good, "AMT_BootCapabilities").unwrap().contains(&("IDER".into(), "true".into())));
        assert_eq!(ask("192.0.2.1").get("admin", "wrong", "AMT_BootCapabilities"), Err(Error::LoginRefused));
        assert_eq!(value(&ask("192.0.2.1").list("admin", good, "CIM_AssociatedPowerManagementService").unwrap()[0], "PowerState"), Some("2"));
        assert_eq!(ask("192.0.2.1").version(), Ok(Some("16.1.25.2124".into())));
        assert_eq!(ask("not-amt.example").version(), Ok(None));
        assert!(matches!(ask("away.example").version(), Err(Error::NoAnswer(_))));
    }
}
