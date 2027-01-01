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

usage: yalp FILE...

Several files open as stacked tracks. WAV is read directly; anything else is
converted to a temporary WAV with the first of ffmpeg, mpv, mplayer, vlc or sox
that works. Press ? inside for the keys.

  -h, --help      show this
  -V, --version   show the version

environment:
  YALP_COLORS     24bit or 256, for spectrograms (default: as COLORTERM says)
  YALP_CONVERTER  use only this converter
  TMPDIR          where converted audio goes (default /var/tmp)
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
    for a in std::env::args_os().skip(1) {
        match a.to_str() {
            Some("--") if options => options = false,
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

    let mut tracks = Vec::new();
    for path in files {
        match convert::open(&path) {
            Ok((wav, _)) if wav.frames == 0 => {
                eprintln!("yalp: {}: contains no audio", path.display());
                return ExitCode::FAILURE;
            }
            Ok((wav, origin)) => tracks.push(Track {
                name: path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                peaks: Peaks::new(&wav),
                wav,
                origin,
            }),
            Err(e) => {
                eprintln!("yalp: {}: {e}", path.display());
                return ExitCode::FAILURE;
            }
        }
    }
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
    let result = enter().and_then(|()| run(App::new(tracks)));
    leave();
    if let Err(e) = result {
        eprintln!("yalp: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// The real stderr while the screen is ours, or -1.
static STDERR: AtomicI32 = AtomicI32::new(-1);

fn enter() -> io::Result<()> {
    // ALSA likes to print to stderr, which would end up across the screen.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if null >= 0 {
            STDERR.store(libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3), SeqCst);
            libc::dup2(null, 2);
            libc::close(null);
        }
    }
    enable_raw_mode()?;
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
                if app.quit || !event::poll(Duration::ZERO)? {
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
