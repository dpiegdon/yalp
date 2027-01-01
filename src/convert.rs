//! Turning anything that is not a plain WAV into one, using installed tools.

use crate::wav::{Wav, WavError};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::IsTerminal,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering::*},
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
}

const TOOLS: [&str; 5] = ["ffmpeg", "mpv", "mplayer", "vlc", "sox"];

/// A converter that has written nothing for this long is not going to. vlc for
/// one may hang on files it cannot read.
const STALL: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(5);

/// Files converted at the same time. Converters mostly use one core each.
const MAX_PARALLEL: usize = 8;

/// Tells all conversions to stop: after Ctrl-C, or when one has failed.
static ABORT: AtomicBool = AtomicBool::new(false);
static SIGNAL: AtomicI32 = AtomicI32::new(0);
const ABORTED: &str = "interrupted";

extern "C" fn on_signal(signal: libc::c_int) {
    SIGNAL.store(signal, Relaxed);
    ABORT.store(true, Relaxed);
}

pub type Opened = (Wav, Option<Origin>);

/// Open all files, converting several at a time. The result is in the same
/// order; if any fails, the others are stopped and the messages returned.
pub fn open_all(paths: &[PathBuf]) -> Result<Vec<Opened>, Vec<String>> {
    // A handler (rather than the default action) so the temporary directories
    // are removed when the user gives up with Ctrl-C or Ctrl-\.
    let handler = on_signal as *const () as libc::sighandler_t;
    let old = [libc::SIGINT, libc::SIGQUIT].map(|s| (s, unsafe { libc::signal(s, handler) }));
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    let next = AtomicUsize::new(0);
    // What to show for each file while it is being converted.
    let progress: Vec<Mutex<String>> = paths.iter().map(|_| Mutex::default()).collect();
    let mut opened: Vec<Option<Opened>> = paths.iter().map(|_| None).collect();
    let mut errors = Vec::new();

    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        for _ in 0..paths.len().min(cores).min(MAX_PARALLEL) {
            let (tx, next, progress) = (tx.clone(), &next, &progress);
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Relaxed);
                if i >= paths.len() || ABORT.load(Relaxed) {
                    return;
                }
                let result = open(&paths[i], &progress[i]);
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

/// Open a WAV directly, or convert whatever it is first.
fn open(path: &Path, progress: &Mutex<String>) -> Result<Opened, String> {
    match Wav::open(path) {
        Ok(w) if w.frames == 0 => Err("contains no audio".into()),
        Ok(w) => Ok((w, None)),
        Err(WavError::Io(e)) => Err(e.to_string()),
        Err(WavError::Unsupported(why)) => convert(path, progress)
            .map(|(w, o)| (w, Some(o)))
            .map_err(|e| match e.as_str() {
                ABORTED => e,
                _ => format!("{why}, and cannot convert it: {e}"),
            }),
    }
}

fn convert(path: &Path, progress: &Mutex<String>) -> Result<(Wav, Origin), String> {
    // Absolute, so that no file name can be mistaken for an option.
    let input = fs::canonicalize(path).map_err(|e| e.to_string())?;
    let only = std::env::var("YALP_CONVERTER").ok();
    let tools: Vec<_> = TOOLS
        .into_iter()
        .filter(|t| only.as_deref().is_none_or(|o| o == *t) && installed(t))
        .collect();
    if tools.is_empty() {
        return Err(format!("none of these is installed: {}", TOOLS.join(", ")));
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
        let result = run(tool, input, dir.path(), &mut probe, progress);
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

    let name = input
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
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
        let frames: Vec<u64> = open_all(&paths)
            .unwrap()
            .iter()
            .map(|o| o.0.frames)
            .collect();
        assert_eq!(frames, (1..=30).collect::<Vec<_>>());
        fs::remove_file(&paths[7]).unwrap();
        let errors = open_all(&paths).err().unwrap();
        assert!(
            errors.len() == 1 && errors[0].contains("7.wav: No such file"),
            "{errors:?}"
        );
        ABORT.store(false, Relaxed);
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
