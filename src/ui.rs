//! Layout and drawing. `draw` turns the state into a `Canvas` and records what
//! can be clicked in `app.hits`, so what is drawn and what can be clicked come
//! from the same code.
//!
//! Width rules, as in tetron-bmctui:
//!   120 columns or more   navigation, main, details
//!   97 to 119             navigation, main; details on request (d)
//!   below 97              one pane; navigation opens on top of it

use crate::app::{App, F_PASSWORD, FIELDS, Hit, LADYBIRD, Machine, Mode, NAV, Screen, has_desktop, in_path};
use crate::canvas::{Canvas, Kind, Rect, TermStyle};
use crossterm::event::KeyCode;
use std::time::Duration;
use tetron_amttui::amt::{BootDevice, Error, Power, PowerAction};
use tetron_amttui::{console, media};
use tetron_amttui::machine::State;
use tetron_amttui::output::Change;
use tetron_amttui::web::Place;

const WIDE: usize = 120;
const MEDIUM: usize = 97;
const NAV_W: usize = 14;
const DETAILS_W: usize = 24;
const MIN_W: usize = 40;
const MIN_H: usize = 12;

/// A line made of pieces with their own look.
pub type Line = Vec<(String, Kind)>;

fn line(text: impl Into<String>, kind: Kind) -> Line {
    vec![(text.into(), kind)]
}

/// Break text into lines of at most `width` characters, at spaces if possible.
/// Longer words are split, so that nothing is cut off.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out: Vec<String> = vec![];
    let mut now = String::new();
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        if !now.is_empty() && now.chars().count() + 1 + word.len() > width {
            out.push(std::mem::take(&mut now));
        }
        while word.len() > width {
            out.push(word.drain(..width).collect());
        }
        if !now.is_empty() {
            now.push(' ');
        }
        now.extend(word);
    }
    if !now.is_empty() || out.is_empty() {
        out.push(now);
    }
    out
}

/// A time as a short text: `4s`, `2m10s`, `3h5m`.
fn short(d: Duration) -> String {
    match d.as_secs() {
        s @ 0..60 => format!("{s}s"),
        s @ 60..3600 => format!("{}m{}s", s / 60, s % 60),
        s => format!("{}h{}m", s / 3600, s / 60 % 60),
    }
}

fn power_word(p: &Power) -> (&str, Kind) {
    match p {
        Power::On => ("on", Kind::Good),
        Power::Off => ("off", Kind::Warn),
        Power::Sleep => ("sleep", Kind::Warn),
        Power::Other(s) => (s.as_str(), Kind::Warn),
    }
}

/// The state of a machine in one or two words, always with its age. AMT is
/// often away for a short time, so a state without an age says little.
fn state_word(m: &Machine) -> (String, Kind) {
    match (&m.state, &m.power) {
        (None, _) => ("not connected".into(), Kind::Dim),
        (Some(State::Searching), _) => ("searching".into(), Kind::Warn),
        (Some(State::Busy(_)), _) => ("busy".into(), Kind::Warn),
        (Some(State::Lost { since, .. }), _) => (format!("lost {}", short(since.elapsed())), Kind::Warn),
        (Some(State::Stopped(e)), _) => (stop_word(e).into(), Kind::Bad),
        (Some(State::Ready), Some((p, at))) => {
            let (w, k) = power_word(p);
            (format!("{w} {}", short(at.elapsed())), k)
        }
        (Some(State::Ready), None) => ("reading".into(), Kind::Normal),
    }
}

fn stop_word(e: &Error) -> &'static str {
    match e {
        Error::LoginRefused => "LOGIN REFUSED",
        Error::WrongCertificate { .. } => "WRONG CERT",
        Error::NotPinned => "NO CERT YET",
        _ => "ERROR",
    }
}

/// What the user can do about a machine that is not ready.
fn advice(m: &Machine) -> Option<(String, Kind)> {
    match m.state.as_ref()? {
        State::Lost { why, tries, .. } if *why == Error::NotFound.to_string() => {
            Some((format!("{why} (try {tries}). Looking again. After a restart this is normal for a while. If its address has changed, scan the network."), Kind::Warn))
        }
        State::Lost { why, tries, .. } => Some((format!("{why} (try {tries}). Looking again."), Kind::Warn)),
        State::Stopped(e @ (Error::NotPinned | Error::WrongCertificate { .. })) => Some((format!("{e} Key c looks at the certificate."), Kind::Bad)),
        State::Stopped(e) => Some((format!("{e} Key r tries again."), Kind::Bad)),
        State::Busy(step) => Some((step.clone(), Kind::Warn)),
        _ => None,
    }
}

// ----- content of the screens -------------------------------------------------

/// The text of the open screen. Also used for the export.
pub fn content(app: &App, width: usize) -> Vec<Line> {
    match app.screen {
        Screen::Machines => machines(app),
        Screen::Info => app.machine().map(|m| info(m, width)).unwrap_or_default(),
        Screen::Console => vec![],
        Screen::Media => app.machine().map(|m| media_lines(m, width)).unwrap_or_default(),
        Screen::Events => events(app),
    }
}

/// Cut or fill a text to a column, with one space behind it.
fn column(t: &str, w: usize) -> String {
    let t: String = if t.chars().count() > w { t.chars().take(w - 1).chain(['~']).collect() } else { t.into() };
    format!("{t:<w$} ")
}

fn machines(app: &App) -> Vec<Line> {
    if app.machines.is_empty() {
        return vec![
            line("The list is empty.", Kind::Head),
            vec![],
            line("a  adds a machine", Kind::Normal),
            line("s  scans a network for Intel AMT", Kind::Normal),
        ];
    }
    let head = [("NAME", 12), ("STATE", 13), ("AMT ADDRESS", 15), ("OS ADDRESS", 15), ("VERSION", 12)];
    let mut out = vec![line(head.iter().map(|(t, w)| column(t, *w)).collect::<String>() + "NOTE", Kind::Head)];
    for m in &app.machines {
        let (word, kind) = state_word(m);
        let address = m.address.clone().unwrap_or_else(|| m.target.addresses[0].clone());
        let mut l = vec![
            (column(&m.target.name, 12), Kind::Normal),
            (column(&word, 13), kind),
            (column(&address, 15), Kind::Normal),
            (column(&m.os_address().unwrap_or_else(|| "-".into()), 15), Kind::Normal),
            (column(m.version.as_deref().unwrap_or("-"), 12), Kind::Normal),
        ];
        if !m.target.tls {
            l.push(("NO TLS".into(), Kind::Bad));
        }
        out.push(l);
    }
    out
}

/// `name  value`, two of them in a line if there is room.
fn pair(a: (&str, &str), b: (&str, &str), width: usize) -> Vec<Line> {
    let one = |(n, v): (&str, &str)| -> Option<Line> { (!v.is_empty()).then(|| vec![(format!("{n:<10}"), Kind::Dim), (v.to_string(), Kind::Normal)]) };
    let half = width / 2;
    match (one(a), one(b)) {
        (Some(mut x), Some(y)) if width >= 70 && 10 + a.1.chars().count() < half => {
            x.push((" ".repeat(half - 10 - a.1.chars().count()), Kind::Normal));
            x.extend(y);
            vec![x]
        }
        (x, y) => x.into_iter().chain(y).collect(),
    }
}

/// Everything about one machine. Values that AMT does not give are left out.
fn info(m: &Machine, width: usize) -> Vec<Line> {
    let mut v: Vec<Line> = vec![];
    let (word, kind) = match &m.power {
        Some((p, at)) => {
            let (w, k) = power_word(p);
            (format!("{}, {} ago", w.to_uppercase(), short(at.elapsed())), k)
        }
        None => ("not known yet".into(), Kind::Dim),
    };
    let mut first = vec![("Power     ".to_string(), Kind::Dim), (word, kind)];
    if !m.target.tls {
        first.push(("    NO TLS".into(), Kind::Bad));
    }
    v.push(first);
    if let Some((text, kind)) = advice(m) {
        v.extend(wrap(&text, width).into_iter().map(|l| line(l, kind)));
    }
    if let Some((r, at)) = &m.last {
        let (text, kind) = match r {
            Ok(t) => (t, Kind::Good),
            Err(t) => (t, Kind::Bad),
        };
        v.extend(wrap(&format!("Last change, {} ago: {text}", short(at.elapsed())), width).into_iter().map(|l| line(l, kind)));
    }
    let (amt, os) = (m.address.clone().unwrap_or_default(), m.os_address().unwrap_or_default());
    v.extend(pair(("AMT", &amt), ("OS", &os), width));
    v.extend(pair(("Version", m.version.as_deref().unwrap_or("")), ("", ""), width));
    if let Some(i) = &m.inventory {
        v.push(vec![]);
        v.extend(pair(("Model", &i.model), ("Maker", &i.maker), width));
        v.extend(pair(("Serial", &i.serial), ("Board", &i.board), width));
        v.extend(pair(("BIOS", &i.bios), ("Date", &i.bios_date), width));
        v.push(vec![]);
        v.extend(pair(("CPU", &i.cpu), ("", ""), width));
        for (name, list) in [("Memory", &i.memory), ("Disk", &i.disks)] {
            for (n, text) in list.iter().enumerate() {
                v.extend(pair((&format!("{name} {}", n + 1), text), ("", ""), width));
            }
        }
    } else if matches!(m.state, Some(State::Ready)) && !m.missing.iter().any(|(w, _)| *w == "hardware") {
        v.extend([vec![], line("reading the hardware ...", Kind::Dim)]);
    }
    for (what, why) in &m.missing {
        v.push(line(format!("{what} not read: {why}"), Kind::Warn));
    }
    if let Some(e) = &m.events {
        v.extend([vec![], line("Last events", Kind::Head)]);
        v.extend(e.iter().take(5).map(event_line));
    }
    v
}

/// `3.1 GB`, `812 MB`, in units of 1000 as file managers show them.
fn bytes(n: u64) -> String {
    match n {
        0..1_000_000 => format!("{} KB", n / 1000),
        1_000_000..1_000_000_000 => format!("{:.1} MB", n as f64 / 1e6),
        _ => format!("{:.1} GB", n as f64 / 1e9),
    }
}

/// The image, what happened, and how far it was read.
fn media_lines(m: &Machine, width: usize) -> Vec<Line> {
    let d = |t: &str| (format!("{t:<14}"), Kind::Dim);
    let n = |t: String| (t, Kind::Normal);
    let mut v = vec![];
    match &m.image {
        None => {
            v.push(vec![d("CD image"), n("none, f chooses one".into())]);
        }
        Some(i) => {
            v.push(vec![d("CD image"), n(i.path.display().to_string())]);
            let starts = match (i.bios, i.uefi) {
                (true, true) => "UEFI and BIOS machines".into(),
                (false, true) => "UEFI machines".into(),
                (true, false) => "BIOS machines only".into(),
                _ => "no start record found".to_string(),
            };
            v.push(vec![d(""), n(format!("{}, starts {starts}, about {} to read all of it", bytes(i.size), short(i.full_read())))]);
        }
    }
    v.push(vec![d("Second drive"), n(m.second.as_ref().map_or("blank floppy (recommended)".into(), |p| p.display().to_string()))]);
    v.push(vec![]);
    for (at, text) in &m.steps {
        let kind = if text.starts_with("FAILED") { Kind::Bad } else { Kind::Normal };
        for (i, l) in wrap(text, width.saturating_sub(10)).into_iter().enumerate() {
            v.push(vec![(format!("{:<10}", if i == 0 { at } else { "" }), Kind::Dim), (l, kind)]);
        }
    }
    let Some(x) = &m.media else {
        if m.steps.is_empty() {
            for l in wrap("The machine is powered off, gets the image as a CD, and starts from it. Any image that the machine can start from works, nothing in it is changed.", width) {
                v.push(line(l, Kind::Dim));
            }
        }
        return v;
    };
    v.push(vec![]);
    let (text, kind) = match x.state() {
        media::State::Attaching => ("being attached".into(), Kind::Warn),
        media::State::Attached { address, since } => (format!("attached for {} at {address}", short(since.elapsed())), Kind::Good),
        media::State::Lost { since, why } => (format!("LOST for {}: {why}. Attaching it again.", short(since.elapsed())), Kind::Bad),
        media::State::Ended(why) => (why, Kind::Warn),
    };
    v.push(vec![d("Image"), (text, kind)]);
    let p = x.progress();
    if let Some(last) = p.last {
        // No percentage: a system does not read all of it, nor in order.
        v.push(vec![d("Read"), n(format!("{} in total, {} KB/s, last {} ago, now at {} of {}", bytes(p.total), p.speed / 1000, short(last.elapsed()), bytes(p.place), bytes(x.image.size)))]);
    }
    if x.losses() > 0 {
        v.push(vec![d(""), (format!("the connection was lost {} times, last: {}", x.losses(), x.last_loss()), Kind::Warn)]);
    }
    v.push(vec![]);
    let hint = match &m.power {
        Some((Power::Off, _)) => "The machine is off. The image can be detached (x).",
        _ => "The image stays attached until you detach it. Most installers read it to the end. Text of the system shows up on the console (o) only if it uses its serial port, for example console=ttyS4,115200n8.",
    };
    v.extend(wrap(hint, width).into_iter().map(|l| line(l, Kind::Dim)));
    v
}

/// The time without parts of a second and without the zone. The clock of AMT
/// is shown as it is.
fn event_line(e: &tetron_amttui::amt::Event) -> Line {
    let time: String = e.time.chars().take(19).collect();
    vec![(format!("{time}  "), Kind::Dim), (format!("{} {}", column(&e.source, 14), e.text), Kind::Normal)]
}

fn events(app: &App) -> Vec<Line> {
    let list = app.events();
    if list.is_empty() {
        let known = app.machine().is_some_and(|m| m.events.is_some());
        return vec![line(if known { "No events." } else { "The event log was not read yet." }, Kind::Dim)];
    }
    list.into_iter().map(event_line).collect()
}

/// The details pane: more about the machine under the cursor.
fn details(m: &Machine, web: Option<std::net::SocketAddr>, width: usize) -> Vec<Line> {
    let yes = |b: Option<bool>| match b {
        Some(true) => "enabled",
        Some(false) => "DISABLED",
        None => "?",
    };
    let t = &m.target;
    let mut v = vec![line(&t.name, Kind::Head), vec![]];
    let mut put = |name: &str, value: &str, kind| {
        // A long value goes below its name.
        if name.len().max(8) + 1 + value.chars().count() <= width {
            v.push(vec![(format!("{name:<8} "), Kind::Dim), (value.into(), kind)]);
        } else {
            v.push(line(name, Kind::Dim));
            v.extend(wrap(value, width).into_iter().map(|l| line(l, kind)));
        }
    };
    let (word, kind) = state_word(m);
    put("state", &word, kind);
    put("AMT user", &t.user, Kind::Normal);
    if t.tls {
        // The certificate itself is shown by the key c.
        put("TLS", if t.fingerprint.is_some() { "cert saved" } else { "no cert yet" }, Kind::Normal);
    } else {
        put("TLS", "NO TLS", Kind::Bad);
    }
    if let Some(console::State::Open { address, .. }) = m.console.as_ref().map(|c| c.state()) {
        put("console", &format!("open at {address}"), Kind::Good);
        put("note", "the network link of the machine can be slow while the console is open", Kind::Dim);
    }
    if let Some(at) = web {
        put("web page", &at.to_string(), Kind::Good);
    }
    if let Some(f) = &m.features {
        for (n, x) in [("SOL", f.sol), ("IDE-R", f.ider), ("KVM", f.kvm)] {
            put(n, yes(x), Kind::Normal);
        }
        put("consent", f.consent.as_deref().unwrap_or("?"), Kind::Normal);
    }
    // All saved addresses, because AMT can move between them. The one that
    // answered is marked, so that it is clear why there are several.
    v.push(line(if t.addresses.len() > 1 { "addresses" } else { "address" }, Kind::Dim));
    for a in &t.addresses {
        let used = m.address.as_ref() == Some(a);
        let text = if used { format!("{a} (in use)") } else { a.clone() };
        v.extend(wrap(&text, width).into_iter().map(|l| line(l, if used { Kind::Good } else { Kind::Normal })));
    }
    v
}

// ----- drawing ----------------------------------------------------------------

fn inner(r: Rect) -> Rect {
    Rect::new(r.x + 1, r.y + 1, r.w.saturating_sub(2), r.h.saturating_sub(2))
}

fn pane(c: &mut Canvas, r: Rect, title: &str, focus: bool) {
    c.clear(r);
    c.frame(r);
    c.text(r.x + 2, r.y, r.w.saturating_sub(4), &format!(" {title} "), if focus { Kind::Sel } else { Kind::Head });
}

fn put(c: &mut Canvas, x: usize, y: usize, width: usize, l: &Line) {
    let mut at = 0;
    for (t, k) in l {
        c.text(x + at, y, width.saturating_sub(at), t, *k);
        at += t.chars().count();
    }
}

/// Draw labels that can be clicked, one after the other.
fn buttons(app: &mut App, c: &mut Canvas, mut x: usize, y: usize, end: usize, list: &[(&str, Hit, Kind)]) {
    for (label, hit, kind) in list {
        if x + label.len() > end {
            break;
        }
        c.text(x, y, label.len(), label, *kind);
        app.hits.push((Rect::new(x, y, label.len(), 1), *hit));
        x += label.len() + 1;
    }
}

/// Row and column of each label, and of the "more" label if there is one.
type Places = (Vec<(usize, usize)>, Option<(usize, usize)>);

/// Places for labels of these sizes, row by row: a label that does not fit
/// starts a new row. If they need more than `max` rows, the last ones are left
/// out and the second value is the place of a "more" label, whose size depends
/// on how many are missing. So nothing is ever left out without a sign.
fn flow(sizes: &[usize], gap: usize, width: usize, max: usize, more: impl Fn(usize) -> usize) -> Places {
    let place = |sizes: &[usize]| {
        let (mut row, mut x) = (0, 0);
        let mut out = vec![];
        for n in sizes {
            if x > 0 && x + n > width {
                (row, x) = (row + 1, 0);
            }
            out.push((row, x));
            x += n + gap;
        }
        out
    };
    let all = place(sizes);
    if all.last().is_none_or(|(row, _)| *row < max) {
        return (all, None);
    }
    // As many as possible, so that "more" still fits behind them.
    for n in (0..sizes.len()).rev() {
        let mut some = sizes[..n].to_vec();
        some.push(more(sizes.len() - n));
        let mut at = place(&some);
        if let Some(last) = at.pop()
            && (last.0 < max || n == 0)
        {
            return (at, Some(last));
        }
    }
    (vec![], None)
}

fn more_button(n: usize) -> String {
    format!("[ +{n} more ]")
}

/// How many rows these buttons need, at most `max`.
fn button_rows(list: &[(&str, Hit, Kind)], width: usize, max: usize) -> usize {
    let sizes: Vec<usize> = list.iter().map(|b| b.0.len()).collect();
    let (at, more) = flow(&sizes, 1, width, max, |n| more_button(n).len());
    more.or(at.last().copied()).map_or(0, |(row, _)| row + 1)
}

/// Buttons in as many rows as `r` has. If that is not enough, the last one
/// opens the help, which names all keys.
fn button_block(app: &mut App, c: &mut Canvas, r: Rect, list: &[(&str, Hit, Kind)]) {
    let sizes: Vec<usize> = list.iter().map(|b| b.0.len()).collect();
    let (at, more) = flow(&sizes, 1, r.w, r.h, |n| more_button(n).len());
    for ((row, x), b) in at.iter().zip(list) {
        buttons(app, c, r.x + x, r.y + row, r.x + r.w, &[*b]);
    }
    if let Some((row, x)) = more {
        buttons(app, c, r.x + x, r.y + row, r.x + r.w, &[(&more_button(list.len() - at.len()), Hit::Help, Kind::Head)]);
    }
}

fn key(c: char) -> Hit {
    Hit::Key(KeyCode::Char(c))
}

pub fn draw(app: &mut App, w: usize, h: usize) -> Canvas {
    let mut c = Canvas::new(w, h);
    app.hits.clear();
    if w < MIN_W || h < MIN_H {
        c.text(0, 0, w, &format!("terminal too small ({MIN_W}x{MIN_H})"), Kind::Warn);
        return c;
    }
    if app.zoom && app.screen == Screen::Console {
        draw_zoom(app, &mut c);
        draw_mode(app, &mut c);
        return c;
    }
    top_bar(app, &mut c);

    // Panes next to each other share one column of their border.
    let keys = key_rows(app, w, h);
    let (top, height) = (1, h - 2 - keys);
    // The console needs the room more than the details do.
    let show_details = if w >= WIDE && app.screen != Screen::Console { !app.details } else { app.details };
    let (mut left, mut right) = (0, w);
    if w >= MEDIUM {
        left = NAV_W + 1;
        if show_details {
            right = w - DETAILS_W - 1;
        }
    }
    let side = Rect::new(right.saturating_sub(1), top, w + 1 - right.min(w), height);
    if w < MEDIUM && show_details {
        draw_details(app, &mut c, Rect::new(0, top, w, height));
    } else {
        draw_main(app, &mut c, Rect::new(left, top, right - left, height));
        if right < w {
            draw_details(app, &mut c, side);
        }
    }
    if w >= MEDIUM || app.nav {
        draw_nav(app, &mut c, Rect::new(0, top, NAV_W + 2, height));
    }
    bottom(app, &mut c, keys);
    draw_mode(app, &mut c);
    c
}

/// One tab for each machine, with its state. The chosen one is always visible.
fn top_bar(app: &mut App, c: &mut Canvas) {
    const POWER: &str = "[ Power ]";
    let room = c.w - POWER.len() - 1;
    let tabs: Vec<(String, Kind)> = app
        .machines
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let n = if i < 9 { format!("{} ", i + 1) } else { String::new() };
            let (word, kind) = state_word(m);
            (format!("[{n}{} {word}]", m.target.name), if app.current == Some(i) { Kind::Sel } else { kind })
        })
        .collect();
    let chosen = app.current.unwrap_or(0);
    let mut first = 0;
    while first < chosen && tabs[first..=chosen].iter().map(|t| t.0.len() + 1).sum::<usize>() > room {
        first += 1;
    }
    let mut x = 0;
    for (i, (t, kind)) in tabs.iter().enumerate().skip(first) {
        if x + t.len() > room {
            break;
        }
        c.text(x, 0, t.len(), t, *kind);
        app.hits.push((Rect::new(x, 0, t.len(), 1), Hit::Tab(i)));
        x += t.len() + 1;
    }
    let x = c.w - POWER.len();
    buttons(app, c, x, 0, c.w, &[(POWER, key('p'), Kind::Head)]);
}

fn draw_nav(app: &mut App, c: &mut Canvas, r: Rect) {
    pane(c, r, "Screens", app.nav);
    app.hits.push((r, Hit::Nothing));
    let a = inner(r);
    for (i, s) in NAV.iter().enumerate().take(a.h) {
        let open = *s == app.screen;
        let marked = if app.nav { app.nav_at == i } else { open };
        c.line(a.x, a.y + i, a.w, &format!("{} {}", if open { ">" } else { " " }, s.title()), if marked { Kind::Sel } else { Kind::Normal });
        app.hits.push((Rect::new(a.x, a.y + i, a.w, 1), Hit::Nav(i)));
    }
}

fn draw_main(app: &mut App, c: &mut Canvas, r: Rect) {
    let name = app.machine().map(|m| m.target.name.clone()).unwrap_or_default();
    let title = match app.screen {
        Screen::Machines => format!("MACHINES ({})", app.machines.len()),
        Screen::Info => format!("INFO: {name}"),
        Screen::Media => format!("MEDIA: {name}"),
        Screen::Console => format!("CONSOLE: {name}  {}", console_word(app).0),
        Screen::Events => {
            let f = match (app.filtering, app.filter.as_str()) {
                (true, f) => format!("  /{f}_"),
                (false, "") => String::new(),
                (false, f) => format!("  /{f}  (Esc clears)"),
            };
            format!("EVENTS: {name}  {}{f}", app.events().len())
        }
    };
    pane(c, r, &title, !app.nav);
    let a = inner(r);
    if app.screen == Screen::Console {
        return draw_console(app, c, a);
    }
    // A machine that is not found may have got another address.
    let moved = app.machine().is_some_and(|m| matches!(&m.state, Some(State::Lost { why, .. }) if *why == Error::NotFound.to_string()));
    let list: &[(&str, Hit, Kind)] = match app.screen {
        Screen::Console => &[],
        Screen::Media if app.machine().is_some_and(|m| m.media.is_some()) => &[("[ Detach ]", key('x'), Kind::Head), ("[ Console ]", key('o'), Kind::Head), ("[ Power ]", key('p'), Kind::Head)],
        Screen::Media => &[
            ("[ Start from this image ]", ENTER, Kind::Sel),
            ("[ Choose image ]", key('f'), Kind::Head),
            ("[ Second drive ]", key('n'), Kind::Head),
            ("[ Console ]", key('o'), Kind::Head),
        ],
        Screen::Machines if app.machines.is_empty() => &[("[ Add ]", key('a'), Kind::Head), ("[ Scan network ]", key('s'), Kind::Head)],
        Screen::Machines if app.connected(app.at) => &[
            ("[ Info ]", ENTER, Kind::Sel),
            ("[ Disconnect ]", key('D'), Kind::Head),
            ("[ Add ]", key('a'), Kind::Head),
            ("[ Edit ]", key('E'), Kind::Head),
            ("[ Remove ]", key('x'), Kind::Head),
            ("[ Certificate ]", key('c'), Kind::Head),
            ("[ Scan ]", key('s'), Kind::Head),
        ],
        Screen::Machines => &[
            ("[ Connect ]", Hit::Key(KeyCode::Enter), Kind::Sel),
            ("[ Add ]", key('a'), Kind::Head),
            ("[ Edit ]", key('E'), Kind::Head),
            ("[ Remove ]", key('x'), Kind::Head),
            ("[ Certificate ]", key('c'), Kind::Head),
            ("[ Scan network ]", key('s'), Kind::Head),
        ],
        Screen::Info if moved => &[("[ Scan network ]", Hit::Scan, Kind::Sel), ("[ Read again ]", key('r'), Kind::Head), ("[ Disconnect ]", key('D'), Kind::Head)],
        Screen::Info => &[("[ Power ]", key('p'), Kind::Head), ("[ Console ]", key('o'), Kind::Head), ("[ Screen ]", key('w'), Kind::Head), ("[ Boot ISO ]", key('b'), Kind::Head), ("[ Read again ]", key('r'), Kind::Head), ("[ Disconnect ]", key('D'), Kind::Head)],
        Screen::Events => &[("[ Filter ]", key('/'), Kind::Head), ("[ Read again ]", key('r'), Kind::Head), ("[ Export ]", key('e'), Kind::Head)],
    };
    // The last rows are for the buttons, the one above them stays empty. At
    // least three rows are left for the text.
    let width = a.w.saturating_sub(2);
    let below = button_rows(list, a.w - 1, a.h.saturating_sub(4).max(1));
    button_block(app, c, Rect::new(a.x + 1, a.y + a.h - below, a.w - 1, below), list);
    let lines = content(app, width);
    // The head of the list of machines does not scroll.
    let head = usize::from(app.screen == Screen::Machines && !app.machines.is_empty());
    if head == 1 {
        put(c, a.x + 1, a.y, width, &lines[0]);
    }
    let rows = a.h.saturating_sub(1 + below + head).max(1);
    app.rows = rows;
    let body = &lines[head..];
    let cursor = match app.screen {
        Screen::Info | Screen::Console | Screen::Media => None,
        Screen::Machines => (!app.machines.is_empty()).then_some(app.at),
        Screen::Events => (!app.events().is_empty()).then_some(app.at),
    };
    if let Some(at) = cursor {
        app.at = at.min(body.len() - 1);
        app.scroll = app.scroll.clamp((app.at + 1).saturating_sub(rows), app.at);
    }
    app.scroll = app.scroll.min(body.len().saturating_sub(rows));
    for (row, (i, l)) in body.iter().enumerate().skip(app.scroll).take(rows).enumerate() {
        let y = a.y + head + row;
        if cursor == Some(i) && !app.nav {
            // The whole row in one look, so that it is easy to see.
            c.line(a.x, y, a.w, &format!(" {}", l.iter().map(|(t, _)| t.as_str()).collect::<String>()), Kind::Sel);
        } else {
            put(c, a.x + 1, y, width, l);
        }
        if cursor.is_some() {
            app.hits.push((Rect::new(a.x, y, a.w, 1), Hit::Row(i)));
        }
    }
    if app.scroll + rows < body.len() {
        c.text(r.x + r.w.saturating_sub(9), r.y + r.h - 1, 6, " more ", Kind::Head);
    }
}

fn draw_details(app: &mut App, c: &mut Canvas, r: Rect) {
    pane(c, r, "DETAILS", false);
    let a = inner(r);
    let width = a.w.saturating_sub(2);
    let i = if app.screen == Screen::Machines { Some(app.at) } else { app.current };
    let mut lines = match i.and_then(|i| app.machines.get(i)) {
        Some(m) => details(m, app.web.as_ref().map(|w| w.at()), width),
        None => vec![line("No machine chosen.", Kind::Dim)],
    };
    // An event can be longer than its row.
    if app.screen == Screen::Events
        && let Some(e) = app.events().get(app.at)
    {
        lines = [line(&e.source, Kind::Head), vec![]].into_iter().chain(wrap(&e.time, width).into_iter().map(|l| line(l, Kind::Dim))).chain(wrap(&e.text, width).into_iter().map(|l| line(l, Kind::Normal))).collect();
    }
    for (y, l) in lines.iter().take(a.h).enumerate() {
        put(c, a.x + 1, a.y + y, width, l);
    }
}

// ----- console ----------------------------------------------------------------

/// The state of the console in a few words.
fn console_word(app: &App) -> (String, Kind) {
    let Some(c) = app.console() else { return ("not open".into(), Kind::Dim) };
    let back = c.scrolled();
    match c.state() {
        _ if back > 0 => (format!("SCROLLED {back} lines back"), Kind::Warn),
        console::State::Open { since, .. } => (format!("open {}, input {}", short(since.elapsed()), if app.input { "ON" } else { "off" }), Kind::Good),
        console::State::Opening { tries } => (format!("opening, try {tries}"), Kind::Warn),
        console::State::Waiting { tries, .. } => (format!("not open, {tries} tries"), Kind::Warn),
        console::State::Paused => ("closed for the power change".into(), Kind::Warn),
        console::State::Failed(_) => ("FAILED".into(), Kind::Bad),
    }
}

/// A line that helps when there is no text.
fn console_hint(app: &App) -> Option<(String, Kind)> {
    let c = app.console()?;
    match c.state() {
        console::State::Waiting { why, .. } => Some((format!("{why}. Trying again."), Kind::Warn)),
        console::State::Failed(why) => Some((why, Kind::Bad)),
        console::State::Open { since, .. } if !c.heard() && since.elapsed() > Duration::from_secs(5) => {
            Some(("No text yet. Type Enter, or let the system use its serial port, for example console=ttyS4,115200n8".into(), Kind::Dim))
        }
        _ => None,
    }
}

/// Copy the cells of the console into `a`. If it is smaller, the part around
/// the cursor is shown.
fn console_cells(app: &mut App, c: &mut Canvas, a: Rect) {
    app.rows = a.h.max(1);
    let typing = app.typing();
    let Some(con) = app.console() else { return };
    let parser = con.screen();
    let s = parser.screen();
    let (rows, cols) = (usize::from(s.size().0.get()), usize::from(s.size().1.get()));
    let (y0, x0) = (usize::from(s.cursor_position().0), usize::from(s.cursor_position().1));
    // Scrolled back, the top is shown, so that the oldest line can be reached.
    let top = if s.scrollback() > 0 { 0 } else { (y0 + 1).saturating_sub(a.h).min(rows.saturating_sub(a.h)) };
    let left = (x0 + 1).saturating_sub(a.w).min(cols.saturating_sub(a.w));
    for y in 0..a.h.min(rows) {
        for x in 0..a.w.min(cols) {
            let Some(cell) = s.cell((top + y) as u16, (left + x) as u16) else { continue };
            let ch = if cell.is_wide_continuation() { ' ' } else { cell.contents().chars().next().unwrap_or(' ') };
            let mut style = TermStyle::of(cell);
            // The cursor only where typing goes.
            if typing && s.scrollback() == 0 && !s.hide_cursor() && (top + y, left + x) == (y0, x0) {
                style.inverse = !style.inverse;
            }
            c.term_cell(a.x + x, a.y + y, ch, Kind::Term(style));
        }
    }
}

/// The console in its pane, with a line for hints and the buttons below.
fn draw_console(app: &mut App, c: &mut Canvas, a: Rect) {
    let y = a.y + a.h - 1;
    if app.console().is_none() {
        for (i, l) in ["The console is not open.", "", "It shows the text that the machine sends to its serial port: boot menu,", "kernel messages and login, if the system is set up for it.", "AMT allows one console at a time."].iter().enumerate().take(a.h - 2) {
            c.text(a.x + 1, a.y + i, a.w.saturating_sub(2), l, Kind::Normal);
        }
        return buttons(app, c, a.x + 1, y, a.x + a.w, &[("[ Open console ]", key('o'), Kind::Sel), ("[ Power ]", key('p'), Kind::Head)]);
    }
    console_cells(app, c, Rect::new(a.x, a.y, a.w, a.h - 2));
    if let Some((t, k)) = console_hint(app) {
        c.text(a.x + 1, y - 1, a.w.saturating_sub(2), &t, k);
    }
    let input = if app.input { ("[ Input off ]", Hit::InputOff, Kind::Sel) } else { ("[ Input on ]", ENTER, Kind::Head) };
    // One row only: each further one would hide a line of the machine.
    button_block(app, c, Rect::new(a.x + 1, y, a.w - 1, 1), &[input, ("[ Zoom ]", key('z'), Kind::Head), ("[ Close console ]", key('x'), Kind::Head), ("[ Power ]", key('p'), Kind::Head), ("[ Export ]", key('e'), Kind::Head)]);
}

/// The console on the whole terminal, with one line for us.
fn draw_zoom(app: &mut App, c: &mut Canvas) {
    let y = c.h - 1;
    console_cells(app, c, Rect::new(0, 0, c.w, y));
    buttons(app, c, 0, y, c.w, &[("[unzoom]", key('z'), Kind::Head), ("[power]", key('p'), Kind::Head)]);
    let name = app.machine().map(|m| m.target.name.clone()).unwrap_or_default();
    let (word, kind) = console_hint(app).unwrap_or_else(|| console_word(app));
    let keys = if app.typing() { format!("{} then . input off, z unzoom", app.prefix_name()) } else { "Enter types, z unzooms, arrows scroll".into() };
    // A running power change is more important than the keys.
    let keys = app.machine().and_then(|m| if let Some(State::Busy(s)) = &m.state { Some(s.clone()) } else { None }).unwrap_or(keys);
    c.text(17, y, c.w.saturating_sub(17), &format!("{name} | {word} | {keys}"), kind);
}

/// The keys for the bottom rows. Help and quit come first, as in
/// tetron-bmctui: they are never left out.
fn key_hints(app: &App, w: usize) -> Vec<String> {
    let list = match app.screen {
        // Here q and ? go to the machine, so quit is a button.
        Screen::Console if app.typing() => {
            let keys = ". input off  z zoom  p power  [ scroll  ? help";
            let prefix = app.prefix_name();
            if w >= MEDIUM { format!("[ Quit ]  all keys go to the machine, except {prefix}  then: {keys}") } else { format!("[ Quit ]  {prefix} then:  {keys}") }
        }
        screen => format!(
            "? help  q quit  {}",
            match screen {
                Screen::Machines => "Enter connect  D disconnect  a add  E edit  x remove  c certificate  s scan  u unlock  d details",
                Screen::Info => "o console  w screen  p power  u unlock  b boot an ISO  r read again  v events  D disconnect",
                Screen::Media => "Enter start  f choose image  n second drive  x detach  o console  u unlock  p power  Esc back",
                Screen::Console => "Enter type  o open  x close  z zoom  Up/PgUp scroll  p power  e export  Esc back",
                Screen::Events => "/ filter  r read again  e export  Esc back  1-9 machine  p power",
            }
        ),
    };
    // Two spaces separate the keys.
    list.split("  ").map(str::to_string).collect()
}

fn more_keys(n: usize) -> String {
    format!("+{n} more")
}

/// Where the keys go, and "more" if some are left out.
fn key_places(app: &App, keys: &[String], w: usize, h: usize) -> Places {
    // A short window and the console need their lines for other things.
    let max = if h < 16 || app.screen == Screen::Console { 1 } else { 2 };
    let sizes: Vec<usize> = keys.iter().map(|k| k.chars().count()).collect();
    flow(&sizes, 2, w - 1, max, |n| more_keys(n).len())
}

/// How many rows the keys need.
fn key_rows(app: &App, w: usize, h: usize) -> usize {
    let (at, more) = key_places(app, &key_hints(app, w), w, h);
    more.or(at.last().copied()).map_or(1, |(row, _)| row + 1)
}

/// The status line and the keys.
fn bottom(app: &mut App, c: &mut Canvas, rows: usize) {
    let y = c.h - 1 - rows;
    let (lock, kind) = if app.unlocked { ("UNLOCKED", Kind::Warn) } else { ("read-only", Kind::Dim) };
    buttons(app, c, 1, y, c.w, &[(lock, key('u'), kind)]);
    let x = lock.len() + 2;
    // A running power change is more important than an old message.
    let step = app.machine().and_then(|m| if let Some(State::Busy(s)) = &m.state { Some((format!("{}: {s}", m.target.name), Kind::Warn)) } else { None });
    let (text, kind) = step.unwrap_or_else(|| app.status.clone());
    c.text(x, y, c.w.saturating_sub(x), &format!("| {text}"), kind);
    // Each one can be clicked as well.
    let keys = key_hints(app, c.w);
    let (at, more) = key_places(app, &keys, c.w, c.h);
    for ((row, x), part) in at.iter().zip(&keys) {
        let (x, y, n) = (x + 1, y + 1 + row, part.chars().count());
        let word = if part == "[ Quit ]" { part } else { part.split(' ').next().unwrap_or_default() };
        c.text(x, y, n, part, Kind::Dim);
        if let Some(hit) = hint_key(part, word) {
            c.text(x, y, word.len(), word, Kind::Head);
            app.hits.push((Rect::new(x, y, n, 1), hit));
        }
    }
    if let Some((row, x)) = more {
        buttons(app, c, x + 1, y + 1 + row, c.w, &[(&more_keys(keys.len() - at.len()), Hit::Help, Kind::Head)]);
    }
}

/// What a click on a part of the bottom row does. `None`: it names several
/// keys, or it is only text.
fn hint_key(part: &str, word: &str) -> Option<Hit> {
    let mut chars = word.chars();
    Some(match (word, chars.next(), chars.next()) {
        // Both end typing, and have no meaning without the command key.
        _ if part.ends_with(". input off") => Hit::InputOff,
        // Not as keys: a filter that is being typed would take them.
        _ if part == "[ Quit ]" || part == "q quit" => Hit::Quit,
        ("[", ..) => Hit::InputOff,
        ("?", ..) => Hit::Help,
        ("Enter", ..) => ENTER,
        ("Esc", ..) => ESC,
        ("Tab", ..) => Hit::Key(KeyCode::Tab),
        (_, Some(ch), None) => key(ch),
        _ => return None,
    })
}

// ----- dialogs ----------------------------------------------------------------

/// The most rows that the buttons of a dialog may take.
const DIALOG_BUTTONS: usize = 4;

/// A box in the middle for `rows` rows, and the area inside it. The last row
/// of the area is the first one of the buttons. If they need more rows, the
/// box is higher, and those are below the area.
fn dialog(app: &mut App, c: &mut Canvas, title: &str, width: usize, rows: usize, list: &[(&str, Hit, Kind)]) -> Rect {
    let w = (width + 4).min(c.w);
    let extra = button_rows(list, w - 4, DIALOG_BUTTONS).saturating_sub(1);
    let h = (rows + extra + 2).min(c.h);
    let r = Rect::new((c.w - w) / 2, (c.h - h) / 2, w, h);
    // What is behind a dialog can not be clicked.
    app.hits.push((Rect::new(0, 0, c.w, c.h), Hit::Nothing));
    pane(c, r, title, true);
    Rect::new(r.x + 2, r.y + 1, w - 4, h - 2 - extra)
}

/// The buttons of a dialog. Drawn last, so that a long text in a low window
/// can not cover them.
fn dialog_buttons(app: &mut App, c: &mut Canvas, a: Rect, list: &[(&str, Hit, Kind)]) {
    let r = Rect::new(a.x, a.y + a.h - 1, a.w, button_rows(list, a.w, DIALOG_BUTTONS));
    c.clear(r);
    button_block(app, c, r, list);
}

/// The help. In a small window it scrolls, so that every key can be read.
fn help(app: &mut App, c: &mut Canvas, at: usize) {
    let width = 66.min(c.w - 4);
    // Lines that fit keep their columns.
    let lines: Vec<String> = HELP.iter().flat_map(|l| if l.chars().count() <= width { vec![l.to_string()] } else { wrap(l, width) }).collect();
    let list = [("[ Close ]", ESC, Kind::Sel)];
    let a = dialog(app, c, "HELP", width, lines.len() + 2, &list);
    let rows = a.h.saturating_sub(2).max(1);
    let last = lines.len().saturating_sub(rows);
    let at = at.min(last);
    // Scrolling back starts from what is visible, not from further down.
    app.mode = Mode::Help(at);
    for (i, l) in lines.iter().skip(at).take(rows).enumerate() {
        c.text(a.x, a.y + i, a.w, l, Kind::Normal);
    }
    if last > 0 {
        c.text(a.x, a.y + a.h - 2, a.w, &format!("{} to {} of {}: Up, Down", at + 1, at + rows, lines.len()), Kind::Dim);
    }
    dialog_buttons(app, c, a, &list);
}

/// A box with text and buttons below it.
fn text_dialog(app: &mut App, c: &mut Canvas, title: &str, text: &[(String, Kind)], list: &[(&str, Hit, Kind)]) {
    let width = 66.min(c.w - 4);
    let lines: Vec<(String, Kind)> = text.iter().flat_map(|(t, k)| wrap(t, width).into_iter().map(move |l| (l, *k))).collect();
    let a = dialog(app, c, title, width, lines.len() + 2, list);
    for (i, (t, k)) in lines.iter().enumerate().take(a.h.saturating_sub(2)) {
        c.text(a.x, a.y + i, a.w, t, *k);
    }
    dialog_buttons(app, c, a, list);
}

const ESC: Hit = Hit::Key(KeyCode::Esc);
const ENTER: Hit = Hit::Key(KeyCode::Enter);

const HELP: [&str; 26] = [
    "Nothing is contacted until you connect to a machine.",
    "",
    "Enter    connect to the machine under the cursor",
    "1 to 9   connect to that machine",
    "m i o b v  Machines, Info, Console, Media, Events   Tab  choose",
    "p        power menu and next start",
    "w        the screen of the machine, in a browser (MeshCommander)",
    "u        unlock or lock changes",
    "r        read everything again",
    "c        look at the certificate, accept a new one",
    "a E x    add, edit, remove a machine of the list",
    "s        scan a network for Intel AMT",
    "/        filter the events             e    export as text",
    "d        show or hide the details",
    "D        disconnect: stop asking the machine, close its console",
    "Media:   f chooses an image, Enter starts the machine from it,",
    "         x detaches it. Keep the program running meanwhile.",
    "Console: Enter types (after u), x closes, z zooms, arrows scroll.",
    "         While typing, Ctrl-] is the command key: . ends typing,",
    "         z zooms, p opens the power menu, twice sends it.",
    "q        quit",
    "",
    "AMT is often away for a short time, mostly after a power change.",
    "The program looks for it again by itself.",
    "",
    "Changes are written to ~/.local/state/tetron-amttui/audit.log",
];

fn draw_mode(app: &mut App, c: &mut Canvas) {
    match app.mode.clone() {
        Mode::Normal => {}
        Mode::Help(at) => help(app, c, at),
        Mode::Message(title, text) => {
            let t: Vec<_> = text.into_iter().map(|l| (l, Kind::Normal)).collect();
            text_dialog(app, c, &title, &t, &[("[ Close ]", ESC, Kind::Sel)]);
        }
        Mode::Wait(t) => text_dialog(app, c, "PLEASE WAIT", &[(t, Kind::Normal)], &[("[ Cancel (Esc) ]", ESC, Kind::Head)]),
        Mode::Ask { title, text, yes, .. } => text_dialog(app, c, &title, &text, &[(yes, key('y'), Kind::Head), ("[ Cancel (Esc) ]", ESC, Kind::Head)]),
        Mode::Power { at, boot } => power_menu(app, c, at, boot),
        Mode::Form(f) => {
            let title = if f.old.is_some() { "EDIT MACHINE" } else { "ADD MACHINE" };
            let width = 66.min(c.w - 4);
            let notes = ["Several addresses: with a comma between them.", "The password file has mode 0600 and the password in its first line.", "A typed password is saved in such a file."];
            let choices = [("[ Next (Enter) ]", ENTER, Kind::Head), ("[ Cancel (Esc) ]", ESC, Kind::Head)];
            let a = dialog(app, c, title, width, FIELDS.len() + notes.len() + 5, &choices);
            for (i, name) in FIELDS.iter().enumerate() {
                let text = if i == F_PASSWORD { "*".repeat(f.text[i].0.chars().count()) } else { f.text[i].0.clone() };
                let room = a.w.saturating_sub(16);
                // The end is the part that is being typed.
                let skip = text.chars().count().saturating_sub(room - 1);
                let shown: String = text.chars().skip(skip).chain((f.at == i).then_some('_')).collect();
                c.text(a.x, a.y + i, 15, name, Kind::Dim);
                c.line(a.x + 15, a.y + i, room, &shown, if f.at == i { Kind::Sel } else { Kind::Normal });
                app.hits.push((Rect::new(a.x, a.y + i, a.w, 1), Hit::Item(i)));
            }
            for (i, n) in notes.iter().enumerate() {
                c.text(a.x, a.y + FIELDS.len() + 1 + i, a.w, n, Kind::Dim);
            }
            c.text(a.x, (a.y + a.h).saturating_sub(2), a.w, &f.error, Kind::Bad);
            dialog_buttons(app, c, a, &choices);
        }
        Mode::Scan(text) => {
            let t = [(format!("Network: {text}_"), Kind::Head), ("Every address in it is asked whether it is Intel AMT. No password is sent. Only scan a network that is yours.".into(), Kind::Normal)];
            text_dialog(app, c, "SCAN NETWORK", &t, &[("[ Scan (Enter) ]", ENTER, Kind::Head), ("[ Cancel (Esc) ]", ESC, Kind::Head)]);
        }
        Mode::Files { dir, list, at, second } => {
            let title = if second { "SECOND DRIVE" } else { "CD IMAGE" };
            let choices = [("[ Open (Enter) ]", ENTER, Kind::Head), ("[ Up (Backspace) ]", Hit::Key(KeyCode::Backspace), Kind::Head), ("[ Cancel (Esc) ]", ESC, Kind::Head)];
            let a = dialog(app, c, title, 72.min(c.w - 4), list.len().clamp(8, 20).min(c.h - 6) + 4, &choices);
            let shown = dir.display().to_string();
            // The end of a long path says more than its start.
            let skip = shown.chars().count().saturating_sub(a.w);
            c.text(a.x, a.y, a.w, &shown.chars().skip(skip).collect::<String>(), Kind::Dim);
            let rows = a.h.saturating_sub(4).max(1);
            let skip = (at + 1).saturating_sub(rows);
            for (row, (i, (n, is_dir))) in list.iter().enumerate().skip(skip).take(rows).enumerate() {
                c.line(a.x, a.y + 1 + row, a.w, &format!(" {n}{}", if *is_dir { "/" } else { "" }), if i == at { Kind::Sel } else { Kind::Normal });
                app.hits.push((Rect::new(a.x, a.y + 1 + row, a.w, 1), Hit::Item(i)));
            }
            c.text(a.x, a.y + a.h - 2, a.w, "Folders and .iso or .img files. A path can be pasted, letters jump.", Kind::Dim);
            dialog_buttons(app, c, a, &choices);
        }
        Mode::WebWhere { list, at } => {
            let choices = [("[ Start (Enter) ]", ENTER, Kind::Head), ("[ Cancel (Esc) ]", ESC, Kind::Head)];
            let a = dialog(app, c, "SCREEN IN A BROWSER", 70.min(c.w - 4), list.len() + 6, &choices);
            c.text(a.x, a.y, a.w, "Starts MeshCommander. Who may open its page?", Kind::Normal);
            for (i, s) in list.iter().enumerate() {
                let name = match &s.place {
                    Place::Tetron(n) => format!("tetron network {n}"),
                    Place::Local => "local network".into(),
                };
                c.line(a.x, a.y + 2 + i, a.w, &format!(" {}{}", column(&name, 40), s.ip), if i == at { Kind::Sel } else { Kind::Normal });
                app.hits.push((Rect::new(a.x, a.y + 2 + i, a.w, 1), Hit::Item(i)));
            }
            let note = match list[at].place {
                Place::Tetron(_) => "Only its members, from anywhere, and encrypted on the way.",
                Place::Local => "Every computer there. The page is not encrypted on the way.",
            };
            c.text(a.x, a.y + a.h - 3, a.w, note, if list[at].place == Place::Local { Kind::Warn } else { Kind::Dim });
            dialog_buttons(app, c, a, &choices);
        }
        Mode::WebOn => {
            let (Some(url), Some(w), Some(m)) = (app.web_url(), &app.web, app.machine()) else { return };
            let title = format!("SCREEN IN A BROWSER: {}", m.target.name);
            let who = match &w.spot.place {
                _ if w.everywhere => "Open to every computer that reaches this one.".into(),
                Place::Tetron(n) => format!("Open to the tetron network {n}."),
                Place::Local => "Open to every computer in the local network.".into(),
            };
            let text = [
                ("MeshCommander is running. Its page for this machine:".to_string(), Kind::Normal),
                (String::new(), Kind::Normal),
                (url.clone(), Kind::Head),
                (String::new(), Kind::Normal),
                (who, Kind::Dim),
                ("It has no login of its own, but asks for the AMT password. The lock of".into(), Kind::Dim),
                ("this program does not apply there.".into(), Kind::Dim),
                ("A black screen means that no monitor is connected: press n.".into(), Kind::Dim),
                ("tetron-ladybird shows the screen only in a terminal with pictures".into(), Kind::Dim),
                ("(VTium, kitty, Ghostty, WezTerm).".into(), Kind::Dim),
                (String::new(), Kind::Normal),
                ("g browser  l tetron-ladybird  n no monitor  x stop it  Esc close".into(), Kind::Dim),
            ];
            let mut choices = vec![];
            if has_desktop() {
                choices.push(("[ Browser ]", key('g'), Kind::Sel));
            }
            if in_path(LADYBIRD) {
                choices.push(("[ tetron-ladybird ]", key('l'), if choices.is_empty() { Kind::Sel } else { Kind::Head }));
            }
            choices.push(("[ No monitor ]", key('n'), Kind::Head));
            choices.extend([("[ Stop it ]", key('x'), Kind::Head), ("[ Close (Esc) ]", ESC, Kind::Head)]);
            let a = dialog(app, c, &title, url.chars().count().max(70).min(c.w - 4), text.len() + 2, &choices);
            for (i, (t, k)) in text.iter().enumerate() {
                c.text(a.x, a.y + i, a.w, t, *k);
            }
            dialog_buttons(app, c, a, &choices);
        }
        Mode::Output { target, at } => {
            let (t, k) = if app.unlocked { ("[ Show commands (Enter) ]", Kind::Head) } else { ("[ Show commands (Enter) ]", Kind::Dim) };
            let choices = [(t, ENTER, k), ("[ Back (Esc) ]", ESC, Kind::Head)];
            let a = dialog(app, c, "PICTURE WITHOUT A MONITOR", 70.min(c.w - 4), Change::ALL.len() + 11, &choices);
            let text = [
                "Without a monitor Linux switches the graphics outputs off, and the",
                "remote screen is black. This switches one on, over SSH. It needs Linux",
                "on the machine, and a user there who may use sudo.",
            ];
            for (i, t) in text.iter().enumerate() {
                c.text(a.x, a.y + i, a.w, t, Kind::Normal);
            }
            c.text(a.x, a.y + 4, 12, "SSH login", Kind::Dim);
            c.line(a.x + 12, a.y + 4, a.w.saturating_sub(12), &format!("{target}_"), Kind::Sel);
            for (i, w) in Change::ALL.iter().enumerate() {
                c.line(a.x, a.y + 6 + i, a.w, &format!(" ({}) {}", if i == at { "o" } else { " " }, w.label()), if i == at { Kind::Head } else { Kind::Normal });
                app.hits.push((Rect::new(a.x, a.y + 6 + i, a.w, 1), Hit::Item(i)));
            }
            let y = a.y + 7 + Change::ALL.len();
            c.text(a.x, y, a.w, "All commands are shown and asked for before they run. BIOS and boot", Kind::Dim);
            c.text(a.x, y + 1, a.w, "menu stay black, they need a monitor or a dummy plug.", Kind::Dim);
            dialog_buttons(app, c, a, &choices);
        }
        Mode::Found { network, list, at } => {
            let choices = [("[ Add or update (Enter) ]", ENTER, Kind::Head), ("[ Close (Esc) ]", ESC, Kind::Head)];
            let a = dialog(app, c, &format!("FOUND IN {network}"), 66.min(c.w - 4), list.len().min(c.h - 6) + 2, &choices);
            let rows = a.h.saturating_sub(2).max(1);
            let skip = (at + 1).saturating_sub(rows);
            for (row, (i, f)) in list.iter().enumerate().skip(skip).take(rows).enumerate() {
                let note = match app.known(f.certificate).map(|m| &app.machines[m].target) {
                    Some(t) if t.addresses.contains(&f.address) => t.name.clone(),
                    Some(t) => format!("{}, MOVED HERE", t.name),
                    None if f.certificate.is_none() => "new, NO TLS".into(),
                    None => "new".into(),
                };
                let text = format!("{}{}{note}", column(&f.address, 16), column(f.version.as_deref().unwrap_or("not AMT?"), 14));
                c.line(a.x, a.y + row, a.w, &text, if i == at { Kind::Sel } else { Kind::Normal });
                app.hits.push((Rect::new(a.x, a.y + row, a.w, 1), Hit::Item(i)));
            }
            dialog_buttons(app, c, a, &choices);
        }
    }
}

fn power_menu(app: &mut App, c: &mut Canvas, at: usize, boot: BootDevice) {
    let Some(m) = app.machine() else { return };
    let title = format!("POWER: {}  {}", m.target.name, state_word(m).0);
    let mut rows: Vec<(String, bool)> = PowerAction::ALL.iter().map(|a| (if m.offers(*a) { a.label().into() } else { format!("{:<24} not now", a.label()) }, m.offers(*a))).collect();
    rows.extend(BootDevice::ALL.iter().map(|b| {
        let ok = m.can_boot(*b);
        (format!("({}) {}{}", if *b == boot { "o" } else { " " }, b.label(), if ok { "" } else { "   not supported" }), ok)
    }));
    let n = PowerAction::ALL.len();
    let lock = if app.unlocked { "[ Lock (u) ]" } else { "[ Unlock (u) ]" };
    let choices = [("[ Choose (Enter) ]", ENTER, Kind::Head), (lock, key('u'), Kind::Warn), ("[ Close (Esc) ]", ESC, Kind::Head)];
    let a = dialog(app, c, &title, 50.min(c.w - 4), rows.len() + 5, &choices);
    // An empty row and a heading before the boot devices.
    let line_of = |i: usize| i + if i >= n { 2 } else { 0 };
    // In a low window the list scrolls with the cursor. Otherwise an action
    // could be chosen that is not visible.
    let room = a.h.saturating_sub(2).max(1);
    let skip = (line_of(at) + 1).saturating_sub(room);
    let visible = skip..skip + room;
    if visible.contains(&(n + 1)) {
        c.text(a.x, a.y + n + 1 - skip, a.w, "Next start, once, from:", Kind::Dim);
    }
    for (i, (text, ok)) in rows.iter().enumerate().filter(|(i, _)| visible.contains(&line_of(*i))) {
        let y = a.y + line_of(i) - skip;
        let kind = if i == at { Kind::Sel } else if *ok { Kind::Normal } else { Kind::Dim };
        c.line(a.x, y, a.w, &format!(" {text}"), kind);
        app.hits.push((Rect::new(a.x, y, a.w, 1), Hit::Item(i)));
    }
    if skip + room < line_of(rows.len()) || skip > 0 {
        c.text(a.x, a.y + a.h - 2, a.w, "More entries: Up, Down", Kind::Dim);
    } else {
        c.text(a.x, a.y + a.h - 2, a.w, "It is sent together with on, cycle or reset.", Kind::Dim);
    }
    dialog_buttons(app, c, a, &choices);
}

/// Is there something on the screen that gets older every second?
pub fn has_ages(app: &App) -> bool {
    app.machines.iter().any(|m| m.state.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Msg, Options};
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use std::sync::mpsc::{self, Receiver};
    use std::time::Instant;
    use tetron_amttui::amt::{Patience, Target, Tools};
    use tetron_amttui::discover::{Fingerprint, Found, Limits};
    use tetron_amttui::{hosts, machine::Settings, meshcmd, proc::PrivateDir};

    /// The whole program without a terminal, with the fake machine.
    struct Lab {
        app: App,
        rx: Receiver<Msg>,
        dir: PrivateDir,
        size: (usize, usize),
    }

    impl Lab {
        fn new(names: &[&str]) -> Lab {
            let dir = PrivateDir::new().unwrap();
            let from = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
            // With `cp`, not from here: while this process has the copy open for
            // writing, a test next to it can start a program, which inherits the
            // open file, and then Linux refuses to run the script.
            let ok = std::process::Command::new("cp").args([format!("{from}/fake-meshcmd.sh"), format!("{from}/fake-curl.sh")]).arg(dir.path()).status().unwrap();
            assert!(ok.success());
            std::os::unix::fs::symlink(format!("{from}/fixtures"), dir.path().join("fixtures")).unwrap();
            std::fs::write(dir.path().join("state"), "on").unwrap();
            let pass = dir.write("pw", b"s3cret\"\\Pw\n").unwrap().display().to_string();
            let list = dir.path().join("hosts.toml");
            for n in names {
                let t = Target { name: n.to_string(), addresses: vec!["192.0.2.1".into()], user: "admin".into(), pass_file: pass.clone(), fingerprint: None, tls: false };
                hosts::add(&list, &t).unwrap();
            }
            let ms = Duration::from_millis;
            let options = Options {
                list: list.clone(),
                tools: Tools { meshcmd: meshcmd::locate(Some(&dir.path().join("fake-meshcmd.sh"))).unwrap(), curl: dir.path().join("fake-curl.sh").display().to_string() },
                settings: Settings {
                    media: media::Settings { retry: ms(50), ..media::Settings::default() },
                    limits: Limits { connect: ms(300), ..Limits::default() },
                    patience: Patience { tries: 2, gap: ms(50), confirm: ms(500), look: ms(20) },
                    audit_dir: Some(dir.path().join("audit")),
                    ..Settings::default()
                },
                relock: Some(Duration::from_secs(60)),
                export_dir: Some(dir.path().join("exports")),
                console: console::Settings { retry: (ms(50), ms(100)), ..console::Settings::default() },
                prefix: crate::app::DEFAULT_PREFIX,
                web: tetron_amttui::web::Wish::Local,
                web_port: 3150,
            };
            let (tx, rx) = mpsc::channel();
            let machines = if names.is_empty() { vec![] } else { hosts::load(&list).unwrap() };
            Lab { app: App::new(machines, options, tx), rx, dir, size: (120, 32) }
        }

        fn shown(&mut self) -> String {
            let c = draw(&mut self.app, self.size.0, self.size.1);
            (0..self.size.1).map(|y| c.row(y) + "\n").collect()
        }

        fn press(&mut self, keys: &str) {
            for k in keys.chars() {
                let code = match k {
                    '\n' => KeyCode::Enter,
                    '\t' => KeyCode::Tab,
                    '\x1b' => KeyCode::Esc,
                    '^' => KeyCode::Up,
                    '$' => KeyCode::Down,
                    c => KeyCode::Char(c),
                };
                self.app.key(code, KeyModifiers::NONE);
            }
        }

        /// Handle messages until the screen shows this text.
        fn wait_for(&mut self, text: &str) {
            let end = Instant::now() + Duration::from_secs(20);
            while !self.shown().contains(text) {
                assert!(Instant::now() < end, "no {text:?} in\n{}", self.shown());
                if let Ok(m) = self.rx.recv_timeout(Duration::from_millis(50)) {
                    self.app.on_msg(m);
                }
            }
        }

        fn click(&mut self, label: &str) {
            let s = self.shown();
            let (y, x) = s.lines().enumerate().find_map(|(y, l)| l.find(label).map(|x| (y, x))).unwrap_or_else(|| panic!("no {label} in\n{s}"));
            self.app.mouse(MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: x as u16 + 1, row: y as u16, modifiers: KeyModifiers::NONE });
        }

        fn requests(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("requests")).unwrap_or_default()
        }
    }

    #[test]
    fn nothing_is_contacted_before_a_choice() {
        let mut l = Lab::new(&["nuc1", "lab2"]);
        let s = l.shown();
        assert!(s.contains("MACHINES (2)") && s.contains("not connected") && s.contains("NO TLS"), "{s}");
        l.press("piv");
        assert!(l.shown().contains("MACHINES (2)"));
        assert!(l.rx.try_recv().is_err());
    }

    #[test]
    fn info_after_connect_then_a_power_change() {
        let mut l = Lab::new(&["nuc1", "lab2"]);
        l.press("\n");
        for t in ["INFO: nuc1", "NUC13L3Hv5", "i5-1350P", "Last events", "consent", "16.1.25.2124"] {
            l.wait_for(t);
        }
        // Locked: the menu opens, but nothing can be sent.
        l.press("p$\n");
        assert!(l.shown().contains("locked: press u"));
        // AMT does not offer "on" for a machine that is on.
        l.press("^\n");
        assert!(l.shown().contains("does not offer") && l.shown().contains("not now"));
        // Enter does not confirm, Esc sends nothing.
        l.press("u$\n\n");
        assert!(l.shown().contains("Power off (hard): nuc1 (192.0.2.1) now?"), "{}", l.shown());
        l.press("\x1b");
        assert!(l.requests().is_empty());
        // Reset, from the network.
        l.press("p$$$$$\n^^\n");
        assert!(l.shown().contains("starts from: normal, boot menu on console, once") && l.shown().contains("you will not see the menu"), "{}", l.shown());
        l.press("\x1bp$$$$$$\n^^^\n");
        assert!(l.shown().contains("starts from: network (PXE), once"), "{}", l.shown());
        l.press("y");
        l.wait_for("accepted by AMT");
        assert_eq!(l.requests(), "--reset --bootdevice pxe\n");
        l.press("p$\ny");
        l.wait_for("done, confirmed");
        assert!(l.shown().contains("OFF, 0s ago"), "{}", l.shown());
        // "On" is offered at once, also before AMT was asked what it offers now.
        l.wait_for("OFF, ");
        l.press("p");
        assert!(!l.shown().contains("not now"), "{}", l.shown());
        l.press("\x1b");
        let log = std::fs::read_to_string(l.dir.path().join("audit/audit.log")).unwrap();
        assert!(log.contains("machine=nuc1 (192.0.2.1) run Reset (hard), next start: network (PXE)"), "{log}");
        // The other machine was never asked.
        l.press("m");
        assert!(l.shown().contains("lab2 not connected"));
    }

    #[test]
    fn disconnect_and_connect_again() {
        let mut l = Lab::new(&["nuc1"]);
        l.press("D");
        assert!(l.shown().contains("nuc1 is not connected"));
        l.press("\n");
        l.wait_for("NUC13L3Hv5");
        let (c, _typed) = tetron_amttui::console::Console::fake(b"testbox login: ");
        l.app.machines[0].console = Some(c);
        // Not while a change is running.
        l.app.machines[0].booting = true;
        l.press("D");
        assert!(l.shown().contains("a change is running") && l.app.connected(0), "{}", l.shown());
        l.app.machines[0].booting = false;
        l.click("[ Disconnect ]");
        let s = l.shown();
        assert!(s.contains("MACHINES (1)") && s.contains("not connected") && s.contains("nuc1 disconnected"), "{s}");
        assert!(!l.app.connected(0) && l.app.machines[0].console.is_none() && l.requests().is_empty());
        // Late news of the old worker changes nothing.
        std::thread::sleep(Duration::from_millis(300));
        assert!(l.shown().contains("not connected"));
        l.click("[ Connect ]");
        l.wait_for("NUC13L3Hv5");
        l.press("m");
        l.click("[ Disconnect ]");
        assert!(!l.app.connected(0));
    }

    #[test]
    fn the_bottom_row_can_be_clicked() {
        let mut l = Lab::new(&["nuc1"]);
        l.click("? help");
        assert!(l.shown().contains("HELP"));
        // Behind a dialog it is dead.
        l.click("q quit");
        assert!(!l.app.quit);
        l.press("\x1b");
        l.click("Enter connect");
        l.wait_for("NUC13L3Hv5");
        assert!(l.shown().contains("q quit"), "{}", l.shown());
        l.click("u unlock");
        assert!(l.app.unlocked);
        let (c, typed) = tetron_amttui::console::Console::fake(b"testbox login: ");
        l.app.machines[0].console = Some(c);
        l.click("o console");
        l.click("Enter type");
        assert!(l.app.typing());
        // While typing too, and nothing of it goes to the machine.
        l.click("p power");
        assert!(l.shown().contains("POWER: nuc1"));
        l.press("\x1b");
        l.click(". input off");
        assert!(!l.app.input && typed.try_recv().is_err());
        l.click("Esc back");
        assert!(l.shown().contains("MACHINES (1)"));
        l.click("q quit");
        assert!(l.app.quit);
    }

    #[test]
    fn the_quit_button() {
        // On the smallest terminal too.
        let mut l = Lab::new(&["nuc1", "lab2"]);
        l.size = (MIN_W, MIN_H);
        l.click("q quit");
        assert!(l.app.quit);
        // In a filter q is a letter, but the button still quits.
        let mut l = Lab::new(&["nuc1"]);
        l.app.filtering = true;
        l.click("q quit");
        assert!(l.app.quit);
        // While typing, and nothing of it goes to the machine.
        let mut l = Lab::new(&["nuc1"]);
        l.press("\n");
        l.wait_for("NUC13L3Hv5");
        let (c, typed) = tetron_amttui::console::Console::fake(b"testbox login: ");
        l.app.machines[0].console = Some(c);
        l.press("uo\n");
        assert!(l.app.typing());
        l.click("[ Quit ]");
        assert!(l.app.quit && typed.try_recv().is_err());
    }

    #[test]
    fn labels_flow_into_rows() {
        let more = |n: usize| more_keys(n).len();
        assert_eq!(flow(&[5, 5, 5], 1, 20, 1, more), (vec![(0, 0), (0, 6), (0, 12)], None));
        assert_eq!(flow(&[5, 5, 5], 1, 11, 2, more), (vec![(0, 0), (0, 6), (1, 0)], None));
        // Only one row: a label goes, so that "+2 more" fits.
        assert_eq!(flow(&[5, 5, 5], 1, 14, 1, more), (vec![(0, 0)], Some((0, 6))));
        assert_eq!(flow(&[5, 5], 1, 8, 1, more), (vec![], Some((0, 0))));
        assert_eq!(flow(&[], 1, 8, 1, more), (vec![], None));
    }

    /// In every size each button is there, or a sign that some are missing.
    #[test]
    fn nothing_is_left_out_without_a_sign() {
        const ALL: [&str; 6] = ["[ Connect ]", "[ Add ]", "[ Edit ]", "[ Remove ]", "[ Certificate ]", "[ Scan network ]"];
        for w in MIN_W..140 {
            for h in [MIN_H, 15, 16, 24, 40] {
                let mut l = Lab::new(&["nuc1"]);
                l.size = (w, h);
                let s = l.shown();
                assert!(ALL.iter().all(|b| s.contains(b)), "{w}x{h}\n{s}");
                assert!(s.contains("NAME") && s.contains("nuc1 ") && s.contains("? help  q quit"), "{w}x{h}\n{s}");
                assert!(s.contains("d details") || s.contains(" more"), "{w}x{h}\n{s}");
            }
        }
        // A button in a later row works.
        let mut l = Lab::new(&["nuc1"]);
        l.size = (MIN_W, MIN_H);
        l.click("[ Scan network ]");
        assert!(l.shown().contains("SCAN NETWORK") && l.shown().contains("[ Cancel (Esc) ]"), "{}", l.shown());
        l.press("\x1b");
        // "more" opens the help, and that can be read to its end.
        l.click(" more");
        assert!(l.shown().contains("HELP") && !l.shown().contains("Changes are written"), "{}", l.shown());
        l.press(&"$".repeat(99));
        assert!(l.shown().contains("Changes are written"), "{}", l.shown());
        l.press("^^^^^^^^");
        assert!(!l.shown().contains("Changes are written"), "{}", l.shown());
        l.press("\x1b");
        assert!(!l.shown().contains("HELP"));
        // Dialogs too.
        l.app.mode = Mode::Files { dir: "/".into(), list: vec![("..".into(), true)], at: 0, second: false };
        assert!(l.shown().contains("[ Cancel (Esc) ]"), "{}", l.shown());
        l.press("\x1b");
        // The power menu scrolls to the entry under the cursor.
        l.press("\n");
        l.wait_for("INFO: nuc1");
        l.press("p");
        assert!(l.shown().contains("Power on") && l.shown().contains("More entries"), "{}", l.shown());
        l.press(&"$".repeat(20));
        assert!(l.shown().contains("BIOS setup") && !l.shown().contains("Power on"), "{}", l.shown());
        l.press("\x1b");
        // On the console one row stays one row.
        l.app.machines[0].console = Some(tetron_amttui::console::Console::fake(b"testbox login: ").0);
        l.press("uo\n");
        let s = l.shown();
        assert!(s.contains("[ Quit ]") && s.contains("Ctrl-] then:") && s.contains("testbox login:") && s.matches(" more").count() == 2, "{s}");
    }

    #[test]
    fn a_machine_that_is_not_found_offers_a_scan() {
        let mut l = Lab::new(&["nuc1"]);
        l.press("\n");
        l.wait_for("NUC13L3Hv5");
        assert!(l.shown().contains("192.0.2.1 (in use)"), "{}", l.shown());
        l.app.machines[0].state = Some(State::Lost { since: Instant::now(), tries: 3, why: Error::NotFound.to_string() });
        l.click("[ Scan network ]");
        assert!(l.shown().contains("SCAN NETWORK"), "{}", l.shown());
    }

    #[test]
    fn typing_on_the_console() {
        let mut l = Lab::new(&["nuc1"]);
        l.press("\n");
        l.wait_for("NUC13L3Hv5");
        let (c, typed) = tetron_amttui::console::Console::fake(b"testbox login: ");
        l.app.machines[0].console = Some(c);
        l.press("o");
        assert!(l.shown().contains("testbox login:") && l.shown().contains("input off"), "{}", l.shown());
        // Locked: no key goes to the machine.
        l.press("\naa");
        assert!(l.shown().contains("locked: press u") && typed.try_recv().is_err());
        l.press("u\nqp");
        l.app.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        l.app.paste("x\ny");
        let sent = |t: &Receiver<Vec<u8>>| t.try_iter().flatten().collect::<Vec<u8>>();
        assert_eq!(sent(&typed), b"qp\x03x\ry");
        assert!(!l.app.quit && l.shown().contains("input ON"));
        // These would end the session in meshcmd.
        l.app.paste("a\u{e9}b\0c");
        assert!(sent(&typed) == b"abc" && l.shown().contains("only send plain ASCII"));
        // The command key twice sends it once. The wheel and buttons send nothing.
        for _ in 0..2 {
            l.app.key(KeyCode::Char(']'), KeyModifiers::CONTROL);
        }
        assert_eq!(sent(&typed), [0x1d]);
        l.app.mouse(MouseEvent { kind: MouseEventKind::ScrollUp, column: 30, row: 5, modifiers: KeyModifiers::NONE });
        l.click("[ Zoom ]");
        assert!(l.shown().contains("[unzoom]") && l.app.typing());
        l.app.key(KeyCode::Char(']'), KeyModifiers::CONTROL);
        l.press("p");
        assert!(l.shown().contains("POWER: nuc1"), "{}", l.shown());
        l.press("\x1b");
        l.app.tick(Instant::now() + Duration::from_secs(61));
        l.press("z");
        assert!(sent(&typed).is_empty() && l.shown().contains("input off"));
        // Export gives the text, x closes.
        l.press("ex");
        let file = std::fs::read_dir(l.dir.path().join("exports")).unwrap().next().unwrap().unwrap().path();
        assert!(std::fs::read_to_string(file).unwrap().contains("testbox login:"));
        assert!(l.shown().contains("The console is not open"));
    }

    #[test]
    fn choose_an_image_and_ask_before_the_start() {
        let mut l = Lab::new(&["nuc1"]);
        l.press("\n");
        l.wait_for("NUC13L3Hv5");
        l.press("b");
        assert!(l.shown().contains("none, f chooses one") && l.shown().contains("blank floppy"), "{}", l.shown());
        // The chooser shows folders and images only.
        let dir = l.dir.path().join("files");
        std::fs::create_dir_all(dir.join("more")).unwrap();
        for f in ["a.iso", "b.txt", "more/c.ISO"] {
            std::fs::write(dir.join(f), "no start record").unwrap();
        }
        l.app.last_dir = dir.clone();
        l.press("f");
        let s = l.shown();
        assert!(s.contains("a.iso") && s.contains("more/") && !s.contains("b.txt"), "{s}");
        l.press("m\n");
        assert!(l.shown().contains("c.ISO"));
        l.app.key(KeyCode::Backspace, KeyModifiers::NONE);
        l.press("a\n");
        assert!(l.shown().contains("no start record found"), "{}", l.shown());
        // A pasted path, also one that is wrong.
        l.press("f");
        l.app.paste("/no/such.iso");
        assert!(l.shown().contains("No such file") && l.shown().contains("CD IMAGE"));
        l.app.paste(&dir.join("more/c.ISO").display().to_string());
        assert!(l.shown().contains("more/c.ISO"));
        // Locked, then the question with its warnings. Enter is no yes.
        l.press("\n");
        assert!(l.shown().contains("locked: press u"));
        l.press("u\n\n");
        let s = l.shown();
        assert!(s.contains("from c.ISO?") && s.contains("powered off hard") && s.contains("No start record"), "{s}");
        l.press("\x1b");
        assert!(l.requests().is_empty() && l.app.machines[0].media.is_none());
    }

    #[test]
    fn an_image_in_use_is_not_taken_away_by_accident() {
        let mut l = Lab::new(&["nuc1"]);
        l.press("\n");
        l.wait_for("NUC13L3Hv5");
        let file = l.dir.write("x.iso", b"data").unwrap();
        let image = media::check(&file).unwrap();
        let m = &mut l.app.machines[0];
        // It looks for a machine that does not answer. That is enough here.
        m.media = Some(std::sync::Arc::new(media::Media::attach(
            Target { addresses: vec!["127.23.0.9".into()], ..m.target.clone() },
            l.app.options.tools.clone(),
            l.app.options.settings.limits,
            l.app.options.settings.media,
            image,
            None,
        )));
        l.press("bx");
        assert!(l.shown().contains("Detach anyway") && !l.app.machines[0].media.as_ref().unwrap().finished());
        l.press("\x1bq");
        assert!(l.shown().contains("Quit anyway") && !l.app.quit);
        l.press("\x1bupu$$\n");
        l.press("\x1b");
        l.press("mx");
        assert!(l.shown().contains("Detach it first"), "{}", l.shown());
        // Off: nothing is asked.
        l.app.machines[0].power = Some((Power::Off, Instant::now()));
        l.press("bx");
        let end = Instant::now() + Duration::from_secs(5);
        while l.app.machines[0].media.is_some() {
            assert!(Instant::now() < end);
            l.app.tick(Instant::now());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(l.shown().contains("image: detached"));
        l.press("q");
        assert!(l.app.quit);
    }

    #[test]
    fn off_is_offered_while_the_console_is_open() {
        let mut l = Lab::new(&["nuc1"]);
        l.press("\n");
        l.wait_for("NUC13L3Hv5");
        // What a real machine lists with an open console, and when it is off.
        let m = &mut l.app.machines[0];
        m.capabilities.as_mut().unwrap().power = vec![10, 11];
        assert_eq!(PowerAction::ALL.map(|a| m.offers(a)), [false, true, true, true]);
        m.capabilities.as_mut().unwrap().power = vec![2];
        assert_eq!(PowerAction::ALL.map(|a| m.offers(a)), [true, false, false, false]);
        // The console is closed before the power off.
        l.app.machines[0].capabilities.as_mut().unwrap().power = vec![10, 11];
        l.app.machines[0].console = Some(tetron_amttui::console::Console::fake(b"").0);
        l.press("up$\ny");
        l.wait_for("done, confirmed");
        assert_eq!(l.requests(), "--poweroff\n");
    }

    #[test]
    fn idle_time_locks_and_closes_the_question() {
        let mut l = Lab::new(&["nuc1"]);
        l.press("\n");
        l.wait_for("NUC13L3Hv5");
        l.press("up$\n");
        assert!(l.shown().contains("UNLOCKED") && l.shown().contains("now?"));
        l.app.tick(Instant::now() + Duration::from_secs(61));
        l.press("y");
        assert!(l.shown().contains("read-only") && l.requests().is_empty());
    }

    #[test]
    fn add_edit_and_remove_by_mouse() {
        let mut l = Lab::new(&[]);
        assert!(l.shown().contains("The list is empty"));
        l.click("[ Add ]");
        l.press("nuc9\t127.15.0.9\t\t\tsecret");
        assert!(l.shown().contains("******") && !l.shown().contains("secret"));
        // A bad password file keeps the form open and says why.
        for _ in 0..6 {
            l.app.key(KeyCode::Backspace, KeyModifiers::NONE);
        }
        l.press("\n");
        assert!(l.shown().contains("ADD MACHINE"));
        let pass = l.dir.path().join("pw").display().to_string();
        l.press("^");
        l.app.paste(&format!("{pass}\nsecond line"));
        l.press("\n");
        l.wait_for("No AMT answers");
        l.click("[ Save (y) ]");
        assert!(l.shown().contains("nuc9 added to the list"));
        assert_eq!(hosts::load(&l.dir.path().join("hosts.toml")).unwrap()[0].addresses, ["127.15.0.9"]);
        // Without a certificate the password is not sent.
        l.press("\n");
        l.wait_for("NO CERT YET");
        assert!(l.shown().contains("Password not sent. Key c"));
        l.press("m");
        l.click("[ Remove ]");
        l.press("y");
        assert!(l.shown().contains("The list is empty"));
        assert_eq!(hosts::load(&l.dir.path().join("hosts.toml")).unwrap(), []);
    }

    #[test]
    fn a_machine_that_moved_is_updated_from_the_scan() {
        let mut l = Lab::new(&["nuc1"]);
        let f = Fingerprint::parse(&"ab".repeat(32)).unwrap();
        (l.app.machines[0].target.fingerprint, l.app.machines[0].target.tls) = (Some(f), true);
        let found = |a: &str, c| Found { address: a.into(), certificate: c, version: Some("16.1".into()) };
        let list = vec![found("192.0.2.7", Some(f)), found("192.0.2.8", None)];
        l.app.mode = Mode::Found { network: "192.0.2.0/24".into(), list, at: 0 };
        let s = l.shown();
        assert!(s.contains("nuc1, MOVED HERE") && s.contains("new, NO TLS"), "{s}");
        l.press("\n");
        assert_eq!(hosts::load(&l.dir.path().join("hosts.toml")).unwrap()[0].addresses, ["192.0.2.7", "192.0.2.1"]);
    }

    #[test]
    fn the_screen_in_a_browser_starts_and_ends() {
        let mut l = Lab::new(&["nuc1"]);
        // No machine, no page.
        l.press("w");
        assert!(l.shown().contains("choose a machine first"));
        l.press("\n");
        l.wait_for("NUC13L3Hv5");
        l.click("[ Screen ]");
        let s = l.shown();
        assert!(s.contains("Who may open its page?") && s.contains("local network") && s.contains("not encrypted"), "{s}");
        l.press("\n");
        let s = l.shown();
        let port = l.app.web.as_ref().expect(&s).port;
        // The stand-in is no tested meshcmd, so the page is open everywhere.
        assert!(s.contains(&format!(":{port}/?host=192.0.2.1&user=admin&tls=0&kvm=1")) && s.contains("Open to every computer that reaches"), "{s}");
        assert!(!s.contains("s3cret"));
        assert_eq!(l.requests(), format!("web open {port}\n"));
        assert_eq!(tetron_amttui::web::remembered(&l.dir.path().join("audit")), Some(Place::Local));
        // It goes on behind the closed dialog, and `w` shows it again.
        l.press("\x1b");
        assert!(!l.shown().contains("IN A BROWSER"));
        l.press("w");
        assert!(l.shown().contains("IN A BROWSER: nuc1"));
        // No monitor: locked, then with a bad login, then ready to be asked.
        l.click("[ No monitor ]");
        assert!(l.shown().contains("PICTURE WITHOUT A MONITOR") && l.shown().contains("@192.0.2.1_"), "{}", l.shown());
        l.press("$\n");
        assert!(l.app.foreground.is_none() && l.shown().contains("locked: press Esc twice"));
        l.press("\x1b\x1buwn; x\n");
        assert!(l.app.foreground.is_none() && l.shown().contains("no login for ssh"));
        for _ in 0..3 {
            l.app.key(KeyCode::Backspace, KeyModifiers::NONE);
        }
        l.press("$\n");
        let Some(crate::app::Foreground::Output { name, target, what }) = l.app.foreground.take() else { panic!("{}", l.shown()) };
        assert!(name == "nuc1" && target.ends_with("@192.0.2.1") && what == Change::Always, "{target} {what:?}");
        assert!(l.shown().contains("IN A BROWSER: nuc1"));
        let at = l.app.web.as_ref().unwrap().at();
        l.press("x");
        assert!(l.app.web.is_none() && l.shown().contains("closed for everybody"));
        assert!(std::net::TcpStream::connect(at).is_err());
        // A network that is not there: no other one is offered instead.
        l.app.options.web = tetron_amttui::web::Wish::Network("nowhere".into());
        l.press("w");
        assert!(l.shown().contains("network nowhere is not there") && !l.shown().contains("Who may"), "{}", l.shown());
        // Only tetron was asked for, and that can not be promised here.
        let spot = tetron_amttui::web::Spot { place: Place::Tetron("home".into()), ip: [127, 0, 0, 1].into() };
        l.app.mode = Mode::WebWhere { list: vec![spot], at: 0 };
        assert!(l.shown().contains("tetron network home") && l.shown().contains("Only its members"));
        l.press("\n");
        assert!(l.app.web.is_none() && l.shown().contains("can not be limited to tetron"), "{}", l.shown());
    }

    #[test]
    fn another_certificate_is_named_as_such() {
        let mut l = Lab::new(&["nuc1"]);
        let (a, b) = (Fingerprint::parse(&"ab".repeat(32)).unwrap(), Fingerprint::parse(&"cd".repeat(32)).unwrap());
        (l.app.machines[0].target.fingerprint, l.app.machines[0].target.tls) = (Some(a), true);
        let target = l.app.machines[0].target.clone();
        l.press("c");
        // The answer of the thread, without waiting for it.
        let draft = crate::app::Draft::of(&target);
        l.app.on_msg(Msg::Identified(Box::new(draft), Some(Found { address: "192.0.2.1".into(), certificate: Some(b), version: None })));
        let s = l.shown();
        assert!(s.contains("ANOTHER CERTIFICATE THAN BEFORE") && s.contains("does not say that it is AMT"), "{s}");
        l.press("y");
        assert_eq!(hosts::load(&l.dir.path().join("hosts.toml")).unwrap()[0].fingerprint, Some(b));
    }

    #[test]
    fn events_filter_and_export() {
        let mut l = Lab::new(&["nuc1"]);
        l.press("\n");
        l.wait_for("Last events");
        l.press("v/video\n");
        let s = l.shown();
        assert!(s.contains("No video device") && !s.contains("USB resource"), "{s}");
        l.press("e");
        let file = std::fs::read_dir(l.dir.path().join("exports")).unwrap().next().unwrap().unwrap().path();
        assert!(std::fs::read_to_string(file).unwrap().contains("No video device"));
    }

    /// No size and no dialog may crash the drawing.
    #[test]
    fn every_size_draws() {
        let mut l = Lab::new(&["nuc1", "a-machine-with-a-very-long-name", "lab3"]);
        l.press("\n");
        l.wait_for("Last events");
        for keys in ["", "p", "\x1b?", "\x1bv", "\t", "\x1bm", "a", "\x1bs", "\x1bx", "\x1bd"] {
            l.press(keys);
            for w in [1, 39, 40, 60, 96, 97, 119, 120, 200] {
                for h in [1, 11, 12, 24, 60] {
                    let c = draw(&mut l.app, w, h);
                    assert_eq!((c.w, c.h), (w, h));
                }
            }
        }
        assert_eq!([short(Duration::from_secs(4)), short(Duration::from_secs(130)), short(Duration::from_secs(11100))], ["4s", "2m10s", "3h5m"]);
    }
}
