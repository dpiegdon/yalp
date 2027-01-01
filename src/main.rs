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
    cell::Cell,
    io::{self, BufWriter, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
    rc::Rc,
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
  YALP_COLORS     24bit or 256, for spectrograms (default: as COLORTERM says,
                  but 256 while moving if the terminal is slow)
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

    let opened = match convert::open_all(&files) {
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

/// Adds up the time that writing takes, which is long if the terminal is slow.
struct Timed<W> {
    to: W,
    spent: Rc<Cell<Duration>>,
}

impl<W: Write> Timed<W> {
    fn time<T>(&mut self, f: impl FnOnce(&mut W) -> T) -> T {
        let start = Instant::now();
        let result = f(&mut self.to);
        self.spent.set(self.spent.get() + start.elapsed());
        result
    }
}

impl<W: Write> Write for Timed<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.time(|w| w.write(data))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.time(|w| w.flush())
    }
}

/// Finds out how far the terminal is behind. Many accept output at once and
/// work through it later, so ask for something and see how long the answer
/// takes: it comes after all that was sent before.
struct Probe {
    /// How long an answer takes when there is nothing else to do.
    idle: Option<Duration>,
    /// When to ask again, while watching.
    next: Option<Instant>,
    answers: bool,
}

impl Probe {
    const EVERY: Duration = Duration::from_millis(500);

    /// Input that arrives meanwhile is kept. Gives up after 2 s.
    fn ask() -> Option<Duration> {
        let start = Instant::now();
        cursor::position().ok().map(|_| start.elapsed())
    }

    fn before_frame(&mut self, watch: bool) {
        if !watch || !self.answers {
            self.next = None;
        } else if self.next.is_none() {
            let took = Self::ask();
            self.answers = took.is_some();
            self.idle = self.idle.into_iter().chain(took).min();
            self.next = Some(Instant::now() + Self::EVERY);
        }
    }

    fn after_frame(&mut self) -> Option<Duration> {
        if self.next? > Instant::now() {
            return None;
        }
        // No answer, though there was one before: far behind.
        let took = Self::ask().unwrap_or(Duration::MAX);
        self.next = Some(Instant::now() + Self::EVERY);
        Some(took.saturating_sub(self.idle?))
    }
}

fn run(mut app: App) -> io::Result<()> {
    let writing = Rc::new(Cell::new(Duration::ZERO));
    let out = Timed {
        to: io::stdout(),
        spent: writing.clone(),
    };
    let out = BufWriter::with_capacity(1 << 16, out);
    let mut term = Terminal::new(CrosstermBackend::new(out))?;
    let mut probe = Probe {
        idle: None,
        next: None,
        answers: true,
    };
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
        if app.dirty {
            probe.before_frame(app.watch_terminal());
        }
        let now = Instant::now();
        if app.dirty && now >= next_frame {
            app.dirty = false;
            writing.set(Duration::ZERO);
            queue!(term.backend_mut(), BeginSynchronizedUpdate)?;
            term.draw(|f| ui::draw(f, &mut app))?;
            queue!(term.backend_mut(), EndSynchronizedUpdate)?;
            term.backend_mut().flush()?;
            // On a slow terminal (or line), draw less often instead of
            // letting input wait behind a backlog of output.
            let took = now.elapsed();
            next_frame = now + took + took.min(Duration::from_millis(200));
            app.frame_sent(writing.get());
            if let Some(behind) = probe.after_frame() {
                app.terminal_behind(behind);
            }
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
