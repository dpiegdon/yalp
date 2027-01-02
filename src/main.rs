mod app;
mod audio;
mod convert;
mod peaks;
mod spectrum;
#[cfg(test)]
mod tests;
mod ui;
mod wav;

use app::App;
use peaks::Peaks;
use ratatui::{
    backend::CrosstermBackend,
    crossterm::{
        cursor,
        event::{self, DisableMouseCapture, EnableMouseCapture, Event},
        execute, queue,
        terminal::{
            disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, EndSynchronizedUpdate,
            EnterAlternateScreen, LeaveAlternateScreen,
        },
    },
    Terminal,
};
use std::{
    io::{self, BufWriter, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
    sync::{
        atomic::{AtomicI32, Ordering::*},
        Arc,
    },
    time::{Duration, Instant},
};
use wav::Wav;

const USAGE: &str = "\
yalp: fast, read-only multitrack audio player for the terminal

usage: yalp [OPTION]... FILE...

Several files open as stacked tracks. WAV is read directly; anything else is
converted to a temporary WAV with the first of ffmpeg, mpv, mplayer, vlc or sox
that works. Press ? inside for the keys.

  -n, --noautoplay      do not start to play at once
      --colors WHICH    24bit or 256, for spectrograms (default: as COLORTERM
                        says, but 256 while the view rolls with the playhead)
      --converter TOOL  use only this one of the above
  -h, --help            show this
  -V, --version         show the version

Converted audio goes to TMPDIR (default /var/tmp).
";

pub struct Track {
    pub name: String,
    pub wav: Wav,
    pub peaks: Peaks,
    pub origin: Option<convert::Origin>,
}

/// The common timeline counts frames of the file with the highest rate.
pub fn timeline_rate(tracks: &[Track]) -> u32 {
    tracks.iter().map(|t| t.wav.rate).max().unwrap_or(48000)
}

fn main() -> ExitCode {
    let mut files = Vec::new();
    let mut options = true;
    let mut play = true;
    let mut colors = "";
    let mut converter = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        // Options with a value: `--name value` or `--name=value`.
        let (name, value) = match a.to_str().and_then(|a| a.split_once('=')) {
            Some((name, value)) => (Some(name), Some(value.into())),
            None => (a.to_str(), None),
        };
        let choices: &[&'static str] = match name {
            Some("--colors") if options => &["24bit", "256"],
            Some("--converter") if options => &convert::TOOLS,
            _ => &[],
        };
        if let (Some(name), false) = (name, choices.is_empty()) {
            let value = value.or_else(|| args.next());
            let Some(&choice) = choices
                .iter()
                .find(|c| value.as_deref() == Some(c.as_ref()))
            else {
                eprintln!("yalp: {name} needs one of: {}", choices.join(", "));
                return ExitCode::from(2);
            };
            match name {
                "--colors" => colors = choice,
                _ => converter = Some(choice),
            }
            continue;
        }
        match a.to_str() {
            Some("--") if options => options = false,
            Some("-n" | "--noautoplay") if options => play = false,
            Some("-h" | "--help") if options => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            Some("-V" | "--version") if options => {
                println!("yalp {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            Some(o) if options && o.len() > 1 && o.starts_with('-') => {
                eprintln!("yalp: unknown option {o}\n\n{USAGE}");
                return ExitCode::from(2);
            }
            _ => files.push(PathBuf::from(a)),
        }
    }
    if files.is_empty() {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    }

    let opened = match convert::open_all(&files, converter) {
        Ok(o) => o,
        Err(errors) => {
            errors.iter().for_each(|e| eprintln!("yalp: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let tracks: Vec<Track> = files
        .iter()
        .zip(opened)
        .map(|(path, (wav, origin))| Track {
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            peaks: Peaks::new(&wav),
            wav,
            origin,
        })
        .collect();
    if !io::stdout().is_terminal() {
        eprintln!("yalp: needs a terminal");
        return ExitCode::FAILURE;
    }

    let tracks = Arc::new(tracks);
    // Leave a core for drawing and playing.
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    for _ in 0..cores.saturating_sub(1).clamp(1, 8) {
        let tracks = tracks.clone();
        std::thread::spawn(move || tracks.iter().for_each(|t| t.peaks.work(&t.wav)));
    }

    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |p| {
        leave();
        hook(p);
    }));
    let mut app = App::new(tracks, colors);
    if play {
        app.act(app::Action::PlayPause);
    }
    let result = enter().and_then(|()| run(app));
    leave();
    if let Err(e) = result {
        eprintln!("yalp: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// The real stderr while the screen is ours, or -1.
static STDERR: AtomicI32 = AtomicI32::new(-1);

/// ALSA likes to print to stderr, which would end up across the screen.
fn mute_stderr() {
    if STDERR.load(SeqCst) >= 0 {
        return;
    }
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if null >= 0 {
            STDERR.store(libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3), SeqCst);
            libc::dup2(null, 2);
            libc::close(null);
        }
    }
}

/// Whether the terminal is ours, and not the shell's after `bg`.
fn in_foreground() -> bool {
    let owner = unsafe { libc::tcgetpgrp(1) };
    owner < 0 || owner == unsafe { libc::getpgrp() }
}

fn enter() -> io::Result<()> {
    mute_stderr();
    // From the background this stops us until we are in the foreground.
    while let Err(e) = enable_raw_mode() {
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableMouseCapture,
        cursor::Hide
    )
}

fn leave() {
    let _ = execute!(
        io::stdout(),
        DisableMouseCapture,
        LeaveAlternateScreen,
        cursor::Show
    );
    let _ = disable_raw_mode();
    let fd = STDERR.swap(-1, SeqCst);
    if fd >= 0 {
        unsafe {
            libc::dup2(fd, 2);
            libc::close(fd);
        }
    }
}

fn run(mut app: App) -> io::Result<()> {
    let out = BufWriter::with_capacity(1 << 16, io::stdout());
    let mut term = Terminal::new(CrosstermBackend::new(out))?;
    let mut reading = true;
    let mut next_frame = Instant::now();
    while !app.quit {
        if let Some(signal) = app.signal.take() {
            let playing = app.release_audio();
            leave();
            // To the whole process group, as the terminal would do it. This
            // returns when we are continued, or not at all.
            unsafe { libc::kill(0, signal) };
            mute_stderr();
            if playing {
                app.act(app::Action::PlayPause);
            }
            // After `bg`, play on without a screen until `fg`.
            while !in_foreground() {
                app.tick();
                std::thread::sleep(Duration::from_millis(50));
            }
            enter()?;
            term.clear()?;
            app.dirty = true;
        }
        app.tick();
        let now = Instant::now();
        if app.dirty && now >= next_frame {
            app.dirty = false;
            queue!(term.backend_mut(), BeginSynchronizedUpdate)?;
            term.draw(|f| ui::draw(f, &mut app))?;
            queue!(term.backend_mut(), EndSynchronizedUpdate)?;
            term.backend_mut().flush()?;
            // On a slow terminal (or line), draw less often instead of
            // letting input wait behind a backlog of output.
            let took = now.elapsed();
            next_frame = now + took + took.min(Duration::from_millis(200));
        }
        let mut wait = app.patience();
        if reading {
            // The last part may have been finished since it was drawn.
            wait = wait.min(Duration::from_millis(30));
        }
        if app.dirty {
            wait = wait.min(next_frame.saturating_duration_since(Instant::now()));
        }
        if event::poll(wait)? {
            // Take everything that is waiting, then draw once.
            loop {
                match event::read()? {
                    Event::Key(k) => app.key(k),
                    Event::Mouse(m) => app.mouse(m),
                    Event::Resize(..) => app.dirty = true,
                    _ => {}
                }
                if app.quit || app.signal.is_some() || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        if reading {
            reading = app.tracks.iter().any(|t| !t.peaks.complete());
            app.dirty = true;
        }
    }
    Ok(())
}
