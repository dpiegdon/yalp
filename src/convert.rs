//! Turning anything that is not a plain WAV into one, using installed tools.

use crate::wav::{Wav, WavError};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering::*},
    time::{Duration, Instant},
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

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_: libc::c_int) {
    INTERRUPTED.store(true, Relaxed);
}

/// Open a WAV directly, or convert whatever it is first.
pub fn open(path: &Path) -> Result<(Wav, Option<Origin>), String> {
    match Wav::open(path) {
        Ok(w) => Ok((w, None)),
        Err(WavError::Io(e)) => Err(e.to_string()),
        Err(WavError::Unsupported(why)) => convert(path)
            .map(|(w, o)| (w, Some(o)))
            .map_err(|e| format!("{why}, and cannot convert it: {e}")),
    }
}

fn convert(path: &Path) -> Result<(Wav, Origin), String> {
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
    // Other tools know no more formats, but may take a text file for a playlist
    // and open what it mentions. Still do as told if one was asked for.
    if only.is_none() && probe.as_ref().is_some_and(|p| p.codec.is_none()) {
        return Err("there is no audio in it".into());
    }

    // A handler (rather than the default action) so the temporary directory
    // is removed when the user gives up with Ctrl-C.
    let old = unsafe { libc::signal(libc::SIGINT, on_sigint as *const () as libc::sighandler_t) };
    let result = convert_with(&input, &tools, probe);
    unsafe { libc::signal(libc::SIGINT, old) };
    result
}

fn convert_with(
    input: &Path,
    tools: &[&'static str],
    probe: Option<Probe>,
) -> Result<(Wav, Origin), String> {
    let mut probe = probe.unwrap_or_default();
    let mut errors = Vec::new();
    for &tool in tools {
        let dir = temp_dir().map_err(|e| format!("no temporary directory: {e}"))?;
        let result = run(tool, input, dir.path(), &mut probe);
        if INTERRUPTED.load(Relaxed) {
            return Err("interrupted".into());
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

fn run(tool: &'static str, input: &Path, dir: &Path, probe: &mut Probe) -> Result<(), String> {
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

    let tty = std::io::stderr().is_terminal();
    let name = input
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let expected = probe.duration.zip(probe.bytes_per_sec).map(|(d, b)| d * b);
    let mut polls = 0u32;
    let mut written = 0;
    let mut last_progress = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        if INTERRUPTED.load(Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            break Default::default();
        }
        if polls % 20 == 10 {
            let size = fs::metadata(dir.join("out.wav")).map_or(0, |m| m.len());
            if size != written {
                written = size;
                last_progress = Instant::now();
            } else if last_progress.elapsed() > STALL {
                let _ = child.kill();
                let _ = child.wait();
                if tty {
                    eprint!("\r\x1b[K");
                }
                return Err("got stuck".into());
            }
        }
        if tty && polls % 20 == 10 {
            let size = written as f64;
            let progress = match expected {
                Some(e) if e > 0.0 && tool == "ffmpeg" => {
                    format!("{:.0}%", (size / e * 100.0).min(99.0))
                }
                _ => format!("{:.0} MB", size / 1e6),
            };
            eprint!("\r\x1b[Kconverting {name} with {tool}: {progress}");
            let _ = std::io::stderr().flush();
        }
        polls += 1;
        std::thread::sleep(Duration::from_millis(5));
    };
    if tty && polls > 10 {
        eprint!("\r\x1b[K");
    }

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
