//! tetron-amttui: terminal UI for Intel AMT (vPro) machines, around `meshcmd`.

mod app;
mod canvas;
mod export;
mod ui;

use app::{App, Options};
use crossterm::event::{self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyEventKind};
use crossterm::{cursor, execute, queue, terminal};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tetron_amttui::amt::{Target, Tools};
use tetron_amttui::machine::Settings;
use tetron_amttui::{audit, hosts, meshcmd, proc};

const USAGE: &str = "tetron-amttui: terminal UI for Intel AMT (vPro) machines, using meshcmd

usage: tetron-amttui [options]

It starts on the list of machines and contacts nothing until one is chosen.

  --hosts FILE        list of machines, mode 0600
                      (default ~/.config/tetron-amttui/hosts.toml)
  --refresh SECONDS   read the power state of connected machines this often,
                      5 to 3600 (default 15, 0 only on request)
  --relock MINUTES    lock changes after this idle time (default 15, 0 never)
  --export-dir DIR    where exported screens go
                      (default ~/.local/state/tetron-amttui/exports)
  --meshcmd FILE      the meshcmd program (default: /usr/lib/tetron-amttui,
                      then the PATH)
  --curl FILE         the curl program (default: from the PATH)
  -V, --version       show the version
  -h, --help          show this text

Passwords are read from private files and are never accepted here.
Changes are recorded in ~/.local/state/tetron-amttui/audit.log";

fn parse_args() -> Result<(Vec<Target>, Options), String> {
    let mut settings = Settings::default();
    let (mut list, mut tool, mut curl) = (hosts::default_path(), None, "curl".to_string());
    let mut relock = 15;
    let mut export_dir = audit::state_dir().map(|d| d.join("exports"));
    let mut given = false;
    let mut it = std::env::args().skip(1);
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
            "--relock" => relock = value()?.parse().ok().filter(|m| *m <= 100_000u64).ok_or("--relock needs a number of minutes")?,
            "--refresh" => {
                let s = value()?.parse().ok().filter(|s| *s == 0 || (5..=3600).contains(s)).ok_or("--refresh needs 0, or 5 to 3600 seconds")?;
                settings.refresh = Duration::from_secs(s);
            }
            _ => return Err(format!("unknown argument {a}\n\n{USAGE}")),
        }
    }
    let list = list.ok_or("no HOME, use --hosts")?;
    // No list is normal at the first start. A list that was named must exist.
    let machines = if given || list.exists() { hosts::load(&list)? } else { vec![] };
    let tools = Tools { meshcmd: meshcmd::locate(tool.as_deref()).map_err(|e| format!("{e}. Use --meshcmd FILE."))?, curl };
    let relock = (relock > 0).then(|| Duration::from_secs(relock * 60));
    Ok((machines, Options { list, tools, settings, relock, export_dir }))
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
        let waiting = event::poll(Duration::from_millis(100))?;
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
    let r = parse_args().and_then(|(m, o)| run(m, o).map_err(|e| e.to_string()));
    if let Err(e) = r {
        eprintln!("tetron-amttui: {e}");
        std::process::exit(1);
    }
}
