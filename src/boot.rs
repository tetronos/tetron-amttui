//! `tetron-amttui boot HOST IMAGE`: the same as the Media screen, without
//! screens, for use in a script or over a slow connection.

use crate::canvas::safe_char;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tetron_amttui::amt::{Power, Target, Tools};
use tetron_amttui::machine::{self, Command, News, Settings, State};
use tetron_amttui::media::{self, Image};
use tetron_amttui::console::clock;

pub struct Job {
    pub name: String,
    pub image: PathBuf,
    pub second: Option<PathBuf>,
    /// The user allowed to turn off a machine that is on.
    pub power_off: bool,
}

/// A machine reads its start image within half a minute after power on. If
/// nothing was read after this time it started from something else.
const UNUSED: Duration = Duration::from_secs(120);

/// Set by Ctrl-C and by a request to end.
static END: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    // Nothing else is allowed in here. The loop looks at it.
    END.store(true, Ordering::Relaxed);
}

/// Ctrl-C, a closed terminal or `kill` must not just end the program: the image
/// is detached first, so that AMT does not keep a dead session.
fn catch_signals() {
    let f = on_signal as extern "C" fn(libc::c_int);
    for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores into an atomic.
        unsafe { libc::signal(s, f as libc::sighandler_t) };
    }
}

fn say(text: &str) {
    println!("{} {}", clock(), text.chars().map(safe_char).collect::<String>());
    let _ = io::stdout().flush();
}

/// Start the machine, then serve the image until the machine is off again.
pub fn run(machines: Vec<Target>, tools: Tools, mut settings: Settings, job: Job) -> Result<(), String> {
    let target = machines.into_iter().find(|t| t.name == job.name).ok_or(format!("no machine named {} in the list", job.name))?;
    let image: Image = media::check(&job.image)?;
    if !image.bios && !image.uefi {
        say("warning: no start record was found in this file");
    }
    // The end is found by looking at the power state.
    if settings.refresh.is_zero() {
        settings.refresh = Duration::from_secs(15);
    }
    let gone = 4 * settings.refresh.as_secs().max(60);
    catch_signals();
    let (tx, rx) = mpsc::channel();
    let worker = machine::start(target, tools, settings, move |n| drop(tx.send(n)));
    let result = serve(&rx, &worker, image, &job, Duration::from_secs(gone));
    worker.stop();
    while !worker.finished() {
        std::thread::sleep(Duration::from_millis(50));
    }
    result
}

fn serve(rx: &mpsc::Receiver<News>, worker: &machine::Handle, image: Image, job: &Job, patience: Duration) -> Result<(), String> {
    let (mut sent, mut started, mut offs) = (false, false, 0);
    let mut medium: Option<std::sync::Arc<media::Media>> = None;
    let mut shown = Instant::now();
    let mut started_at = None;
    let mut warned = false;
    let begin = Instant::now();
    let mut lost = 0;
    let end = |m: &Option<std::sync::Arc<media::Media>>| {
        if let Some(m) = m {
            m.detach();
            while !m.finished() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };
    loop {
        if END.load(Ordering::Relaxed) {
            say(if medium.is_some() { "ended on request, detaching the image" } else { "ended on request" });
            end(&medium);
            return Ok(());
        }
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(News::State(State::Stopped(e))) if !started => {
                end(&medium);
                return Err(e.to_string());
            }
            Ok(News::State(State::Busy(step))) => say(&step),
            Ok(News::State(State::Lost { why, tries: 1, .. })) => say(&format!("{why}. Looking again.")),
            Ok(News::Address(a)) if !sent => say(&format!("{} found at {a}", job.name)),
            Ok(News::Power(p)) if !sent => {
                if p != Power::Off && !job.power_off {
                    return Err(format!("{} is not off. Shut it down first, or use --power-off to turn it off hard.", job.name));
                }
                sent = true;
                worker.send(Command::Image { image: image.clone(), second: job.second.clone(), asked: Instant::now() });
            }
            // Twice, because a restart can look like "off" for a moment.
            Ok(News::Power(p)) if started => {
                offs = if p == Power::Off { offs + 1 } else { 0 };
                if offs == 2 {
                    say("the machine is off, detaching the image");
                    end(&medium);
                    return Ok(());
                }
            }
            Ok(News::Media(m)) => medium = Some(m),
            Ok(News::Result(Ok(t))) => {
                say(&t);
                say("the image stays attached until the machine is off. Do not stop this before (Ctrl-C detaches it).");
                started = true;
            }
            Ok(News::Result(Err(e))) => {
                // Still attached means that the machine may have started.
                if !medium.as_ref().is_some_and(|m| matches!(m.state(), media::State::Attached { .. })) {
                    end(&medium);
                    return Err(e);
                }
                say(&e);
                started = true;
            }
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("the worker ended".into()),
        }
        if !sent && begin.elapsed() > patience {
            return Err(format!("{} was not reached", job.name));
        }
        if let Some(m) = medium.as_ref().filter(|_| started) {
            if let media::State::Ended(why) = m.state() {
                return Err(format!("the image is not attached any more: {why}"));
            }
            if m.losses() != lost {
                lost = m.losses();
                say(&format!("the connection of the image was lost ({}), attaching it again (loss {lost})", m.last_loss()));
            }
            let p = m.progress();
            let since = *started_at.get_or_insert_with(Instant::now);
            if !warned && p.total == 0 && since.elapsed() >= UNUSED {
                warned = true;
                say("warning: the machine has read nothing from the image, it probably started from something else");
            }
            if shown.elapsed() >= Duration::from_secs(30) {
                shown = Instant::now();
                say(&format!("read {} MB in total, {} KB/s, at {} of {} MB", p.total / 1_000_000, p.speed / 1000, p.place / 1_000_000, m.image.size / 1_000_000));
            }
        }
    }
}
