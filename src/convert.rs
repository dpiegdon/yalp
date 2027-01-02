//! Turning anything that is not a plain WAV into one, using installed tools.

use crate::wav::{Wav, WavError};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{IsTerminal, Read},
    os::{fd::AsRawFd, unix::fs::FileExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering::*},
        mpsc, Mutex,
    },
    time::Duration,
};

/// What the original file was, before conversion.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Origin {
    pub tool: &'static str,
    pub codec: Option<String>,
    pub bitrate: Option<u64>,
    /// The bit rate is file size / duration, not something a tool reported.
    pub estimated: bool,
}

#[derive(Default, Debug)]
struct Probe {
    codec: Option<String>,
    bitrate: Option<u64>,
    duration: Option<f64>,
    bytes_per_sec: Option<f64>,
    pcm: Option<&'static str>,
    rate: u32,
    channels: u16,
}

pub const TOOLS: [&str; 5] = ["ffmpeg", "mpv", "mplayer", "vlc", "sox"];

/// A converter that has written nothing for this long is not going to. vlc for
/// one may hang on files it cannot read.
const STALL: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(5);

/// One converter runs at a time for so many cores, rounded up. ffmpeg has
/// threads for reading, decoding, converting and writing.
const CORES_EACH: usize = 3;

/// Long files of these codecs are decoded in several parts at once. Others
/// either do not start in the middle with the exact samples, or are rare.
const SPLIT: [&str; 2] = ["flac", "mp3"];
/// All in whole seconds, which are whole samples at any rate. Parts are not
/// shorter than this.
const MIN_PART: u64 = 60;
/// Decoders start this much earlier: MP3 frames depend on those before.
const RUN_UP: u64 = 1;
/// Each part goes on into the next one for this long, to compare them.
const OVERLAP: u64 = 2;

/// Tells all conversions to stop: after Ctrl-C, or when one has failed.
static ABORT: AtomicBool = AtomicBool::new(false);
static SIGNAL: AtomicI32 = AtomicI32::new(0);
const ABORTED: &str = "interrupted";

extern "C" fn on_signal(signal: libc::c_int) {
    SIGNAL.store(signal, Relaxed);
    ABORT.store(true, Relaxed);
}

pub type Opened = (Wav, Option<Origin>);

/// Open all files, converting several at a time, with the tool `only` if one is
/// given. The result is in the same order; if any fails, the others are stopped
/// and the messages returned.
pub fn open_all(paths: &[PathBuf], only: Option<&str>) -> Result<Vec<Opened>, Vec<String>> {
    // A handler (rather than the default action) so the temporary directories
    // are removed when the user gives up with Ctrl-C or Ctrl-\.
    let handler = on_signal as *const () as libc::sighandler_t;
    let old = [libc::SIGINT, libc::SIGQUIT].map(|s| (s, unsafe { libc::signal(s, handler) }));
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    let limit = cores.div_ceil(CORES_EACH);
    let conversions = paths.iter().filter(|p| !is_riff(p)).count();
    let parts = limit / conversions.max(1);
    let next = AtomicUsize::new(0);
    // What to show for each file while it is being converted.
    let progress: Vec<Mutex<String>> = paths.iter().map(|_| Mutex::default()).collect();
    let mut opened: Vec<Option<Opened>> = paths.iter().map(|_| None).collect();
    let mut errors = Vec::new();

    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        for _ in 0..paths.len().min(limit) {
            let (tx, next, progress) = (tx.clone(), &next, &progress);
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Relaxed);
                if i >= paths.len() || ABORT.load(Relaxed) {
                    return;
                }
                let result = open(&paths[i], only, parts, &progress[i]);
                progress[i].lock().unwrap().clear();
                let _ = tx.send((i, result));
            });
        }
        drop(tx);
        let mut shown = false;
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok((i, Ok(o))) => opened[i] = Some(o),
                Ok((i, Err(e))) => {
                    ABORT.store(true, Relaxed);
                    errors.push((i, e));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => shown |= show(&progress),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if shown {
            eprint!("\r\x1b[K");
        }
    });
    for (signal, old) in old {
        unsafe { libc::signal(signal, old) };
    }
    if SIGNAL.load(Relaxed) == libc::SIGQUIT {
        unsafe { libc::raise(libc::SIGQUIT) };
    }

    // Only the actual failures are of interest, not what they stopped.
    errors.retain(|(_, e)| e != ABORTED);
    errors.sort();
    if !errors.is_empty() {
        let text = |(i, e): &(usize, String)| format!("{}: {e}", paths[*i].display());
        return Err(errors.iter().map(text).collect());
    }
    let opened: Option<Vec<_>> = opened.into_iter().collect();
    opened.ok_or_else(|| vec![ABORTED.to_string()])
}

/// One line for everything that is going on, cut to the width of the terminal.
fn show(progress: &[Mutex<String>]) -> bool {
    let current: Vec<String> = progress
        .iter()
        .map(|p| p.lock().unwrap().clone())
        .filter(|p| !p.is_empty())
        .collect();
    if current.is_empty() || !std::io::stderr().is_terminal() {
        return false;
    }
    let width = ratatui::crossterm::terminal::size().map_or(80, |s| s.0 as usize);
    let line = format!("converting {}", current.join(", "));
    let line: String = line.chars().take(width.saturating_sub(1)).collect();
    eprint!("\r\x1b[K{line}");
    true
}

/// A first guess at what needs no conversion.
fn is_riff(path: &Path) -> bool {
    let mut id = [0; 4];
    let read = File::open(path).and_then(|mut f| f.read_exact(&mut id));
    read.is_ok() && matches!(&id, b"RIFF" | b"RF64" | b"BW64")
}

/// Open a WAV directly, or convert whatever it is first.
fn open(
    path: &Path,
    only: Option<&str>,
    parts: usize,
    progress: &Mutex<String>,
) -> Result<Opened, String> {
    match Wav::open(path) {
        Ok(w) if w.frames == 0 => Err("contains no audio".into()),
        Ok(w) => Ok((w, None)),
        Err(WavError::Io(e)) => Err(e.to_string()),
        Err(WavError::Unsupported(why)) => convert(path, only, parts, progress)
            .map(|(w, o)| (w, Some(o)))
            .map_err(|e| match e.as_str() {
                ABORTED => e,
                _ => format!("{why}, and cannot convert it: {e}"),
            }),
    }
}

fn convert(
    path: &Path,
    only: Option<&str>,
    parts: usize,
    progress: &Mutex<String>,
) -> Result<(Wav, Origin), String> {
    // Absolute, so that no file name can be mistaken for an option.
    let input = fs::canonicalize(path).map_err(|e| e.to_string())?;
    let tools: Vec<_> = TOOLS
        .into_iter()
        .filter(|t| only.is_none_or(|o| o == *t) && installed(t))
        .collect();
    if tools.is_empty() {
        return Err(match only {
            Some(tool) => format!("{tool} is not installed"),
            None => format!("none of these is installed: {}", TOOLS.join(", ")),
        });
    }

    let probe = ffprobe(&input);
    if ABORT.load(Relaxed) {
        return Err(ABORTED.into());
    }
    // Other tools know no more formats, but may take a text file for a playlist
    // and open what it mentions. Still do as told if one was asked for.
    if only.is_none() && probe.as_ref().is_some_and(|p| p.codec.is_none()) {
        return Err("there is no audio in it".into());
    }

    let input = input.as_path();
    let mut probe = probe.unwrap_or_default();
    let mut errors = Vec::new();
    for tool in tools {
        let dir = temp_dir().map_err(|e| format!("no temporary directory: {e}"))?;
        let parts = match &probe.codec {
            Some(c) if tool == "ffmpeg" && SPLIT.contains(&c.as_str()) => {
                parts.min((probe.duration.unwrap_or(0.0) / MIN_PART as f64) as usize)
            }
            _ => 1,
        };
        // If the parts do not fit together, all in one go.
        let done = parts > 1 && split(input, dir.path(), &probe, parts, progress).is_ok();
        let result = if done || ABORT.load(Relaxed) {
            Ok(())
        } else {
            run(tool, input, dir.path(), &mut probe, progress)
        };
        if ABORT.load(Relaxed) {
            return Err(ABORTED.into());
        }
        // The file is unlinked when `dir` goes away at the end of this scope.
        // The mapping keeps its contents alive exactly as long as we need them.
        let wav = result.and_then(|()| match Wav::open(&dir.path().join("out.wav")) {
            Ok(w) if w.frames > 0 => Ok(w),
            Ok(_) => Err("no audio in the result".into()),
            Err(WavError::Io(e)) => Err(e.to_string()),
            Err(WavError::Unsupported(e)) => Err(e),
        });
        match wav {
            Ok(wav) => {
                if tool == "sox" {
                    soxi(input, &mut probe);
                }
                let mut origin = Origin {
                    tool,
                    codec: probe.codec,
                    bitrate: probe.bitrate,
                    estimated: false,
                };
                if origin.bitrate.is_none() {
                    let secs = wav.frames as f64 / wav.rate as f64;
                    origin.bitrate = fs::metadata(input)
                        .ok()
                        .map(|m| (m.len() as f64 * 8.0 / secs) as u64);
                    origin.estimated = true;
                }
                return Ok((wav, origin));
            }
            Err(e) => errors.push(format!("{tool}: {e}")),
        }
    }
    Err(errors.join("; "))
}

fn installed(tool: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file()))
}

/// Converted audio is large, and /tmp is often a RAM disk.
fn temp_dir() -> std::io::Result<tempfile::TempDir> {
    let mut b = tempfile::Builder::new();
    b.prefix("yalp-");
    if std::env::var_os("TMPDIR").is_none() {
        if let Ok(d) = b.tempdir_in("/var/tmp") {
            return Ok(d);
        }
    }
    b.tempdir()
}

fn args(tool: &str, input: &Path, pcm: &str) -> Vec<OsString> {
    let (before, after): (Vec<&str>, Vec<&str>) = match tool {
        "ffmpeg" => (
            vec!["-nostdin", "-v", "error", "-i"],
            vec!["-map", "0:a:0", "-c:a", pcm, "-rf64", "auto", "out.wav"],
        ),
        "mpv" => (
            vec![
                "--no-config",
                "--no-video",
                "--no-resume-playback",
                "--msg-level=all=error",
                "--no-input-terminal",
                "--ao=pcm",
                "--ao-pcm-file=out.wav",
            ],
            vec![],
        ),
        "mplayer" => (
            vec![
                "-noconfig",
                "all",
                "-noconsolecontrols",
                "-nolirc",
                "-msglevel",
                "all=1:identify=4",
                "-vo",
                "null",
                "-vc",
                "null",
                "-ao",
                "pcm:fast:waveheader:file=out.wav",
            ],
            vec![],
        ),
        "vlc" => (
            vec![
                "-I",
                "dummy",
                "--no-video",
                "--no-sout-video",
                "--play-and-exit",
                "--sout",
                "#transcode{acodec=s16l,vcodec=none}:std{access=file,mux=wav,dst=out.wav}",
            ],
            vec![],
        ),
        "sox" => (vec!["-V1"], vec!["out.wav"]),
        _ => unreachable!("unknown tool {tool}"),
    };
    let mut v: Vec<OsString> = before.into_iter().map(Into::into).collect();
    v.push(input.into());
    v.extend(after.into_iter().map(OsString::from));
    v
}

fn run(
    tool: &'static str,
    input: &Path,
    dir: &Path,
    probe: &mut Probe,
    progress: &Mutex<String>,
) -> Result<(), String> {
    // Output goes to files: nobody has to drain pipes while we wait.
    let (out, err) = (dir.join("stdout"), dir.join("stderr"));
    let create = |p: &PathBuf| File::create(p).map_err(|e| e.to_string());
    let mut child = Command::new(tool)
        .args(args(tool, input, probe.pcm.unwrap_or("pcm_f32le")))
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(create(&out)?)
        .stderr(create(&err)?)
        .spawn()
        .map_err(|e| e.to_string())?;

    let name = file_name(input);
    let expected = probe.duration.zip(probe.bytes_per_sec).map(|(d, b)| d * b);
    let mut polls = 0u32;
    let mut written = 0;
    let mut idle = Duration::ZERO;
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        if ABORT.load(Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            break Default::default();
        }
        if polls % 20 == 10 {
            let size = fs::metadata(dir.join("out.wav")).map_or(0, |m| m.len());
            if size != written {
                written = size;
                idle = Duration::ZERO;
            } else if idle > STALL {
                let _ = child.kill();
                let _ = child.wait();
                return Err("got stuck".into());
            }
            let size = written as f64;
            let amount = match expected {
                Some(e) if e > 0.0 && tool == "ffmpeg" => {
                    format!("{:.0}%", (size / e * 100.0).min(99.0))
                }
                _ => format!("{:.0} MB", size / 1e6),
            };
            *progress.lock().unwrap() = format!("{name} with {tool}: {amount}");
        }
        polls += 1;
        // Not by the clock, which goes on while we are suspended with Ctrl-Z.
        idle += POLL;
        std::thread::sleep(POLL);
    };

    if tool == "mplayer" {
        identify(&fs::read_to_string(&out).unwrap_or_default(), probe);
    }
    if status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&fs::read(&err).unwrap_or_default()).into_owned();
    Err(text
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .unwrap_or("failed")
        .trim()
        .to_string())
}

fn file_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// One of the parts a file is decoded in, in bytes of the decoded audio.
struct Part {
    start: u64,
    /// `None` for the last one: whatever there is.
    end: Option<u64>,
    /// What is decoded first, to be thrown away.
    run_up: u64,
    overlap: u64,
}

/// What two neighbouring parts have both decoded.
#[derive(Default)]
struct Seams {
    /// From the start of the part.
    head: Vec<u8>,
    /// From the start of the next part.
    tail: Vec<u8>,
}

/// Convert with several ffmpegs at once, each decoding a part of the file, to
/// exactly what a single one would give. Fails if that is not certain.
fn split(
    input: &Path,
    dir: &Path,
    probe: &Probe,
    parts: usize,
    progress: &Mutex<String>,
) -> Result<(), String> {
    let (Some(pcm), Some(duration)) = (probe.pcm, probe.duration) else {
        return Err("unknown format".into());
    };
    // With more channels the header would have to tell which is which.
    if probe.rate == 0 || !(1..=2).contains(&probe.channels) {
        return Err("unsuitable format".into());
    }
    let (header, align) = wav_header(pcm, probe.channels, probe.rate);
    let second = probe.rate as u64 * align as u64;
    let length = duration as u64 / parts as u64;
    if length < RUN_UP + OVERLAP {
        return Err("too short".into());
    }
    let path = dir.join("out.wav");
    let out = File::create(&path).map_err(|e| e.to_string())?;
    let name = file_name(input);
    let (written, stop) = (AtomicU64::new(0), AtomicBool::new(false));

    let result = std::thread::scope(|scope| {
        out.write_all_at(&header, 0).map_err(|e| e.to_string())?;
        let workers: Vec<_> = (0..parts as u64)
            .map(|i| {
                let (from, last) = (i * length, i + 1 == parts as u64);
                let run_up = if i == 0 { 0 } else { RUN_UP };
                let part = Part {
                    start: from * second,
                    end: (!last).then_some((from + length) * second),
                    run_up: run_up * second,
                    overlap: OVERLAP * second,
                };
                let mut ffmpeg = Command::new("ffmpeg");
                // One thread each: there are several of them.
                ffmpeg.args(["-nostdin", "-v", "error", "-threads", "1"]);
                if i > 0 {
                    ffmpeg.args(["-ss", &(from - run_up).to_string()]);
                }
                ffmpeg.arg("-i").arg(input).args(["-map", "0:a:0"]);
                if !last {
                    ffmpeg.args(["-t", &(run_up + length + OVERLAP).to_string()]);
                }
                let raw = pcm.trim_start_matches("pcm_");
                ffmpeg.args(["-c:a", pcm, "-f", raw, "pipe:1"]);
                let (out, written, stop) = (&out, &written, &stop);
                let offset = header.len() as u64;
                scope.spawn(move || {
                    let result = decode(ffmpeg, &part, out, offset, written, stop);
                    if result.is_err() {
                        stop.store(true, Relaxed);
                    }
                    result
                })
            })
            .collect();
        let expected = duration * second as f64;
        while !workers.iter().all(|w| w.is_finished()) {
            let done = written.load(Relaxed) as f64 / expected * 100.0;
            *progress.lock().unwrap() = format!("{name} with ffmpeg: {:.0}%", done.min(99.0));
            std::thread::sleep(POLL);
        }
        let seams: Vec<Seams> = workers
            .into_iter()
            .map(|w| w.join().unwrap_or_else(|_| Err("failed".into())))
            .collect::<Result<_, _>>()?;
        for (a, b) in seams.iter().zip(&seams[1..]) {
            // Silence is the same everywhere, and proves nothing.
            let silent = b.head.chunks(align).all(|f| *f == b.head[..align]);
            if a.tail != b.head || silent {
                return Err("the parts do not fit together".to_string());
            }
        }
        Ok(())
    });
    if result.is_err() {
        let _ = fs::remove_file(&path);
    }
    result
}

/// Put what a decoder writes where it belongs in the file.
fn decode(
    mut command: Command,
    part: &Part,
    out: &File,
    offset: u64,
    written: &AtomicU64,
    stop: &AtomicBool,
) -> Result<Seams, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut pipe = child.stdout.take().unwrap();
    let mut seams = Seams::default();
    let mut read = || -> Result<u64, String> {
        let mut buf = vec![0; 1 << 18];
        // Where in the decoded audio we are.
        let mut at = part.start - part.run_up;
        let mut idle = Duration::ZERO;
        loop {
            if ABORT.load(Relaxed) || stop.load(Relaxed) {
                return Err(ABORTED.into());
            }
            let mut poll = libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let wait = Duration::from_millis(50);
            if unsafe { libc::poll(&mut poll, 1, wait.as_millis() as i32) } <= 0 {
                idle += wait;
                if idle > STALL {
                    return Err("got stuck".into());
                }
                continue;
            }
            idle = Duration::ZERO;
            let n = pipe.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(at);
            }
            let data = &buf[..n];
            // The piece of it that lies between two places.
            let piece = |from: u64, to: u64| {
                let cut = |p: u64| p.saturating_sub(at).min(n as u64) as usize;
                &data[cut(from)..cut(to).max(cut(from))]
            };
            let end = part.end.unwrap_or(u64::MAX);
            let own = piece(part.start, end);
            out.write_all_at(own, offset + at.max(part.start))
                .map_err(|e| e.to_string())?;
            written.fetch_add(own.len() as u64, Relaxed);
            let head = piece(part.start, part.start + part.overlap);
            seams.head.extend_from_slice(head);
            if part.end.is_some() {
                seams.tail.extend_from_slice(piece(end, end + part.overlap));
            }
            at += n as u64;
        }
    };
    let result = read();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let at = result?;
    let least = part.end.unwrap_or(part.start) + part.overlap;
    if !status.success() || at < least {
        return Err("ended early".into());
    }
    Ok(seams)
}

/// For audio of any length: its size is left open, `Wav` takes what is there.
/// Also returns the bytes per frame.
fn wav_header(pcm: &str, channels: u16, rate: u32) -> (Vec<u8>, usize) {
    let (tag, bits) = match pcm {
        "pcm_u8" => (1u16, 8u16),
        "pcm_s16le" => (1, 16),
        "pcm_s24le" => (1, 24),
        "pcm_s32le" => (1, 32),
        "pcm_f64le" => (3, 64),
        _ => (3, 32),
    };
    let align = channels * bits / 8;
    let mut h = Vec::new();
    h.extend(b"RIFF\xff\xff\xff\xffWAVEfmt ");
    h.extend(16u32.to_le_bytes());
    h.extend(tag.to_le_bytes());
    h.extend(channels.to_le_bytes());
    h.extend(rate.to_le_bytes());
    h.extend((rate * align as u32).to_le_bytes());
    h.extend(align.to_le_bytes());
    h.extend(bits.to_le_bytes());
    h.extend(b"data\xff\xff\xff\xff");
    (h, align as usize)
}

fn ffprobe(input: &Path) -> Option<Probe> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a:0", "-show_entries"])
        .arg(
            "stream=codec_name,sample_fmt,sample_rate,channels,bits_per_raw_sample,bit_rate\
             :format=bit_rate,duration,nb_streams",
        )
        .args(["-of", "default=noprint_wrappers=0"])
        .arg(input)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    Some(parse_ffprobe(&String::from_utf8_lossy(&out.stdout)))
}

fn parse_ffprobe(text: &str) -> Probe {
    let mut p = Probe::default();
    let (mut in_format, mut container, mut streams) = (false, None, 0);
    let (mut rate, mut channels, mut bits) = (0f64, 0f64, 0u32);
    let mut sample_fmt = String::new();
    for line in text.lines() {
        in_format |= line == "[FORMAT]";
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k {
            "codec_name" => p.codec = Some(v.to_string()),
            "sample_fmt" => sample_fmt = v.trim_end_matches('p').to_string(),
            "sample_rate" => rate = v.parse().unwrap_or(0.0),
            "channels" => channels = v.parse().unwrap_or(0.0),
            "bits_per_raw_sample" => bits = v.parse().unwrap_or(0),
            "bit_rate" if in_format => container = v.parse().ok(),
            "bit_rate" => p.bitrate = v.parse().ok(),
            "duration" => p.duration = v.parse().ok(),
            "nb_streams" => streams = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    // FLAC, Ogg and friends only report a rate for the container. With a
    // single stream that is the audio; otherwise it would include the video.
    if p.bitrate.is_none() && streams == 1 {
        p.bitrate = container;
    }
    // Keep integer sources bit-exact. Lossy codecs decode to float, which
    // also preserves peaks above full scale.
    let (pcm, bytes) = match (sample_fmt.as_str(), bits) {
        ("u8", _) => ("pcm_u8", 1.0),
        ("s16", _) => ("pcm_s16le", 2.0),
        ("s32", 1..=24) => ("pcm_s24le", 3.0),
        ("s32", _) => ("pcm_s32le", 4.0),
        ("dbl", _) => ("pcm_f64le", 8.0),
        _ => ("pcm_f32le", 4.0),
    };
    p.pcm = Some(pcm);
    p.rate = rate as u32;
    p.channels = channels as u16;
    p.bytes_per_sec = Some(rate * channels * bytes);
    p
}

/// Fill gaps from `mplayer -identify`. Later lines are the more precise ones.
fn identify(text: &str, p: &mut Probe) {
    let get = |key: &str| {
        text.lines()
            .filter_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .next_back()
    };
    if p.codec.is_none() {
        p.codec = get("ID_AUDIO_CODEC").map(|c| c.trim_start_matches("ff").to_string());
    }
    if p.bitrate.is_none() {
        p.bitrate = get("ID_AUDIO_BITRATE")
            .and_then(|b| b.parse().ok())
            .filter(|&b| b > 0);
    }
}

fn soxi(input: &Path, p: &mut Probe) {
    let ask = |flag: &str| {
        let out = Command::new("sox")
            .args(["--i", flag])
            .arg(input)
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !s.is_empty()).then_some(s)
    };
    if p.codec.is_none() {
        p.codec = ask("-e");
    }
    if p.bitrate.is_none() {
        p.bitrate = ask("-B").and_then(|s| parse_sox_rate(&s));
    }
}

/// sox prints rates like "128k" or "1.41M".
fn parse_sox_rate(s: &str) -> Option<u64> {
    let (num, mul) = match s.chars().last()? {
        'k' => (&s[..s.len() - 1], 1e3),
        'M' => (&s[..s.len() - 1], 1e6),
        _ => (s, 1.0),
    };
    num.parse::<f64>()
        .ok()
        .filter(|v| *v > 0.0)
        .map(|v| (v * mul) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ffprobe_output() {
        let p = parse_ffprobe(
            "[STREAM]\ncodec_name=mp3\nsample_fmt=fltp\nsample_rate=44100\nchannels=2\n\
             bits_per_raw_sample=0\nbit_rate=192000\n[/STREAM]\n[FORMAT]\nnb_streams=2\n\
             duration=10.5\nbit_rate=200000\n[/FORMAT]\n",
        );
        assert_eq!((p.codec.as_deref(), p.bitrate), (Some("mp3"), Some(192000)));
        assert_eq!(
            (p.pcm, p.bytes_per_sec),
            (Some("pcm_f32le"), Some(352800.0))
        );
        let p = parse_ffprobe(
            "[STREAM]\ncodec_name=flac\nsample_fmt=s32\nbits_per_raw_sample=24\nbit_rate=N/A\n\
             [FORMAT]\nnb_streams=1\nbit_rate=900000\n",
        );
        assert_eq!((p.pcm, p.bitrate), (Some("pcm_s24le"), Some(900000)));
    }

    #[test]
    fn opens_in_order_and_names_what_failed() {
        use crate::wav::tests::wav_bytes;
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = (0..30)
            .map(|i| dir.path().join(format!("{i}.wav")))
            .collect();
        for (i, p) in paths.iter().enumerate() {
            fs::write(p, wav_bytes(1, 16, 1, 8000, &vec![0; 2 * (i + 1)])).unwrap();
        }
        let frames: Vec<u64> = open_all(&paths, None)
            .unwrap()
            .iter()
            .map(|o| o.0.frames)
            .collect();
        assert_eq!(frames, (1..=30).collect::<Vec<_>>());
        fs::remove_file(&paths[7]).unwrap();
        let errors = open_all(&paths, None).err().unwrap();
        assert!(
            errors.len() == 1 && errors[0].contains("7.wav: No such file"),
            "{errors:?}"
        );
        ABORT.store(false, Relaxed);
    }

    /// Decode a file in one go and in parts. Returns both, unless the parts
    /// do not fit.
    fn both(file: &Path, parts: usize) -> (Wav, Result<Wav, String>) {
        let mut probe = ffprobe(file).unwrap();
        let progress = Mutex::default();
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        run("ffmpeg", file, a.path(), &mut probe, &progress).unwrap();
        let split = split(file, b.path(), &probe, parts, &progress);
        assert_eq!(split.is_ok(), b.path().join("out.wav").exists());
        let open = |d: &tempfile::TempDir| Wav::open(&d.path().join("out.wav")).unwrap();
        (open(&a), split.map(|()| open(&b)))
    }

    fn ffmpeg(dir: &Path, args: &str) -> bool {
        let status = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error"])
            .args(args.split_whitespace())
            .current_dir(dir)
            .status();
        status.is_ok_and(|s| s.success())
    }

    #[test]
    fn parts_are_exactly_the_whole() {
        if !installed("ffmpeg") || !installed("ffprobe") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let noise = "-f lavfi -i anoisesrc=d=23.4:c=pink:a=0.4:r";
        let files = [
            ("a.flac", "44100 -ac 2"),
            ("b.flac", "96000 -ac 1 -sample_fmt s32"),
            ("a.mp3", "44100 -ac 2 -b:a 320k"),
            ("b.mp3", "48000 -ac 2 -q:a 4"),
            ("c.mp3", "44100 -ac 2 -q:a 6 -write_xing 0"),
            ("d.mp3", "22050 -ac 1 -b:a 16k"),
        ];
        for (name, how) in files {
            if !ffmpeg(dir.path(), &format!("{noise}={how} {name}")) {
                eprintln!("cannot make {name}");
                continue;
            }
            let (one, parts) = both(&dir.path().join(name), 4);
            let parts = parts.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(
                (one.frames, one.rate, one.channels, one.format),
                (parts.frames, parts.rate, parts.channels, parts.format),
                "{name}"
            );
            for ch in 0..one.channels {
                let differs = (0..one.frames).find(|&f| one.raw(f, ch) != parts.raw(f, ch));
                assert_eq!(differs, None, "{name}");
            }
        }
    }

    #[test]
    fn doubtful_parts_are_refused() {
        if !installed("ffmpeg") || !installed("ffprobe") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // Silence, which fits anywhere.
        if ffmpeg(dir.path(), "-f lavfi -i anullsrc=r=8000 -t 20 s.flac") {
            assert!(both(&dir.path().join("s.flac"), 3).1.is_err());
        }
        // Another sample rate in the middle.
        let noise = "-f lavfi -i anoisesrc=d=12:r";
        if ffmpeg(dir.path(), &format!("{noise}=44100 -b:a 128k a.mp3"))
            && ffmpeg(dir.path(), &format!("{noise}=32000 -b:a 128k b.mp3"))
        {
            let mut all = fs::read(dir.path().join("a.mp3")).unwrap();
            all.extend(fs::read(dir.path().join("b.mp3")).unwrap());
            fs::write(dir.path().join("ab.mp3"), all).unwrap();
            assert!(both(&dir.path().join("ab.mp3"), 3).1.is_err());
        }
    }

    #[test]
    fn text_has_no_audio() {
        let p = parse_ffprobe("");
        assert!(p.codec.is_none());
        let p = parse_ffprobe("[FORMAT]\nnb_streams=1\nduration=N/A\n[/FORMAT]\n");
        assert!(p.codec.is_none());
    }

    #[test]
    fn reads_other_tools() {
        let mut p = Probe::default();
        identify(
            "ID_AUDIO_BITRATE=0\nID_AUDIO_BITRATE=128000\nID_AUDIO_CODEC=ffmp3float\n",
            &mut p,
        );
        assert_eq!(
            (p.codec.as_deref(), p.bitrate),
            (Some("mp3float"), Some(128000))
        );
        assert_eq!(parse_sox_rate("128k"), Some(128000));
        assert_eq!(parse_sox_rate("1.41M"), Some(1410000));
    }
}
