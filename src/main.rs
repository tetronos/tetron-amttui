//! tetron-amttui: terminal UI for Intel AMT (vPro) machines, around `meshcmd`.

mod app;
mod boot;
mod canvas;
mod export;
mod keys;
mod ui;

use app::{App, Options};
use crossterm::event::{self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyEventKind};
use crossterm::{cursor, execute, queue, terminal};
use std::io::{self, Write};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tetron_amttui::amt::{Target, Tools};
use tetron_amttui::machine::Settings;
use tetron_amttui::{audit, console, hosts, meshcmd, proc};

const USAGE: &str = "tetron-amttui: terminal UI for Intel AMT (vPro) machines, using meshcmd

usage: tetron-amttui [options]
       tetron-amttui boot HOST IMAGE [--power-off] [--second FILE] [options]

It starts on the list of machines and contacts nothing until one is chosen.

`boot` starts the machine HOST of the list from a CD image and serves the image
until the machine is off again. It ends with 0 then, and with 1 on a failure.
  --power-off         allow it to turn off a machine that is on (hard, not a
                      clean shutdown). Without this it refuses
  --second FILE       image for the second drive, a virtual floppy
                      (default: a blank one, which Linux needs)

Options:

  --hosts FILE        list of machines, mode 0600
                      (default ~/.config/tetron-amttui/hosts.toml)
  --refresh SECONDS   read the power state of connected machines this often,
                      5 to 3600 (default 15, 0 only on request)
  --relock MINUTES    lock changes after this idle time (default 15, 0 never)
  --console-size CxR  size of the console (default 100x31)
  --scrollback N      console lines that are kept (default 50000, max 200000)
  --prefix CHAR       the command key of the console is Ctrl-CHAR (default ])
  --export-dir DIR    where exported screens go
                      (default ~/.local/state/tetron-amttui/exports)
  --meshcmd FILE      the meshcmd program (default: /usr/lib/tetron-amttui,
                      then the PATH)
  --curl FILE         the curl program (default: from the PATH)
  -V, --version       show the version
  -h, --help          show this text

Passwords are read from private files and are never accepted here.
Changes are recorded in ~/.local/state/tetron-amttui/audit.log";

fn parse_args() -> Result<(Vec<Target>, Options, Option<boot::Job>), String> {
    let mut settings = Settings::default();
    let (mut list, mut tool, mut curl) = (hosts::default_path(), None, "curl".to_string());
    let mut relock = 15;
    let mut export_dir = audit::state_dir().map(|d| d.join("exports"));
    let mut given = false;
    let (mut console, mut prefix) = (console::Settings::default(), app::DEFAULT_PREFIX);
    let mut it = std::env::args().skip(1);
    // Words without a dash, and what belongs to `boot`.
    let (mut words, mut power_off, mut second) = (vec![], false, None);
    while let Some(a) = it.next() {
        let mut value = || it.next().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("tetron-amttui {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--hosts" => (list, given) = (Some(PathBuf::from(value()?)), true),
            "--meshcmd" => tool = Some(PathBuf::from(value()?)),
            "--curl" => curl = value()?,
            "--export-dir" => export_dir = Some(PathBuf::from(value()?)),
            "--console-size" => (console.cols, console.rows) = parse_size(&value()?).ok_or("--console-size needs COLSxROWS, 40x10 to 500x200")?,
            "--scrollback" => console.scrollback = value()?.parse().ok().filter(|n| *n <= 200_000).ok_or("--scrollback needs a number up to 200000")?,
            "--prefix" => prefix = parse_prefix(&value()?).ok_or("--prefix needs one of a-z (not h i j m) or \\ ] ^ _")?,
            "--relock" => relock = value()?.parse().ok().filter(|m| *m <= 100_000u64).ok_or("--relock needs a number of minutes")?,
            "--refresh" => {
                let s = value()?.parse().ok().filter(|s| *s == 0 || (5..=3600).contains(s)).ok_or("--refresh needs 0, or 5 to 3600 seconds")?;
                settings.refresh = Duration::from_secs(s);
            }
            "--power-off" => power_off = true,
            "--second" => second = Some(PathBuf::from(value()?)),
            _ if !a.starts_with('-') => words.push(a),
            _ => return Err(format!("unknown argument {a}\n\n{USAGE}")),
        }
    }
    let job = match words.as_slice() {
        [] if !power_off && second.is_none() => None,
        [cmd, name, image] if cmd == "boot" => Some(boot::Job { name: name.clone(), image: image.into(), second, power_off }),
        _ => return Err(format!("expected: boot HOST IMAGE\n\n{USAGE}")),
    };
    let list = list.ok_or("no HOME, use --hosts")?;
    // No list is normal at the first start. A list that was named must exist.
    let machines = if given || list.exists() { hosts::load(&list)? } else { vec![] };
    let tools = Tools { meshcmd: meshcmd::locate(tool.as_deref()).map_err(|e| format!("{e}\nAnother place is given with --meshcmd FILE."))?, curl };
    let relock = (relock > 0).then(|| Duration::from_secs(relock * 60));
    Ok((machines, Options { list, tools, settings, relock, export_dir, console, prefix }, job))
}

/// `100x31` as columns and rows.
fn parse_size(s: &str) -> Option<(NonZeroU16, NonZeroU16)> {
    let (c, r) = s.split_once('x')?;
    let (c, r): (u16, u16) = (c.parse().ok()?, r.parse().ok()?);
    if !(40..=500).contains(&c) || !(10..=200).contains(&r) {
        return None;
    }
    Some((NonZeroU16::new(c)?, NonZeroU16::new(r)?))
}

/// The command key must be a Ctrl combination that terminals can tell apart
/// from Tab, Enter, Backspace and Esc.
fn parse_prefix(s: &str) -> Option<u8> {
    let mut it = s.chars();
    let (c, None) = (it.next()?, it.next()) else { return None };
    keys::ctrl_byte(c).filter(|b| !c.is_ascii_digit() && ![0, 8, 9, 10, 13, 27].contains(b))
}

/// Raw mode, alternate screen and mouse. Dropping it gives the terminal back,
/// also when the program panics.
struct TermGuard;

impl TermGuard {
    fn enter() -> io::Result<TermGuard> {
        // It exists before the setup, so that half a setup is undone too.
        let g = TermGuard;
        terminal::enable_raw_mode()?;
        execute!(io::stdout(), terminal::EnterAlternateScreen, cursor::Hide, EnableMouseCapture, EnableBracketedPaste)?;
        Ok(g)
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture, cursor::Show, terminal::LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

/// Draw one frame. The synchronized update keeps terminals that know it from
/// showing half of it.
fn redraw(app: &mut App, out: &mut impl Write) -> io::Result<()> {
    let (w, h) = terminal::size()?;
    let frame = ui::draw(app, w.into(), h.into());
    queue!(out, terminal::BeginSynchronizedUpdate)?;
    frame.flush(out)?;
    execute!(out, terminal::EndSynchronizedUpdate)
}

fn run(machines: Vec<Target>, options: Options) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    let tested = meshcmd::tested_version(&options.tools.meshcmd);
    let mut app = App::new(machines, options, tx);
    match tested {
        Ok(Some(_)) => {}
        Ok(None) => app.status = ("this version of meshcmd was not tested with this program".into(), canvas::Kind::Warn),
        Err(e) => app.status = (e, canvas::Kind::Warn),
    }
    let guard = TermGuard::enter()?;
    let mut out = io::stdout();
    redraw(&mut app, &mut out)?;
    let mut drawn = Instant::now();
    while !app.quit {
        let mut dirty = false;
        // What is typed on a console has to show up quickly.
        let wait = if app.console().is_some() { 15 } else { 100 };
        let waiting = event::poll(Duration::from_millis(wait))?;
        // Before the input: a key pressed after the idle limit must find the
        // changes locked.
        let locked = app.unlocked;
        app.tick(Instant::now());
        dirty |= locked != app.unlocked;
        if waiting {
            // One at a time, so that a click always meets what is drawn.
            match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    app.key(k.code, k.modifiers);
                    dirty = true;
                }
                Event::Mouse(m) => dirty |= app.mouse(m),
                Event::Paste(t) => {
                    app.paste(&t);
                    dirty = true;
                }
                Event::Resize(..) => dirty = true,
                _ => {}
            }
        }
        while let Ok(m) = rx.try_recv() {
            app.on_msg(m);
            dirty = true;
        }
        dirty |= app.console().is_some_and(|c| c.take_dirty());
        // Once a second for the ages.
        if dirty || (ui::has_ages(&app) && drawn.elapsed() >= Duration::from_secs(1)) {
            redraw(&mut app, &mut out)?;
            drawn = Instant::now();
        }
    }
    app.stop_all();
    drop(guard);
    // A question that is open is finished, see `Handle::stop`.
    if app.workers_left() > 0 {
        println!("ending the connections ...");
        while app.workers_left() > 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    // A result that came while waiting must not be lost.
    while let Ok(m) = rx.try_recv() {
        if let app::Msg::News(_, tetron_amttui::machine::News::Result(r)) = m {
            println!("{}", r.unwrap_or_else(|e| e).chars().map(canvas::safe_char).collect::<String>());
        }
    }
    Ok(())
}

fn main() {
    proc::sweep();
    let r = parse_args().and_then(|(m, o, job)| match job {
        Some(job) => boot::run(m, o.tools, o.settings, job),
        None => run(m, o).map_err(|e| e.to_string()),
    });
    if let Err(e) = r {
        eprintln!("tetron-amttui: {e}");
        std::process::exit(1);
    }
}
