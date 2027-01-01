//! Playback: a mixer that runs in the audio callback, and the thread owning the device.

use crate::Track;
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, SampleFormat, SizedSample,
};
use std::{
    f64::consts::PI,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*},
        mpsc::{self, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// Length of the fades that keep mute, seek and stop free of clicks.
const FADE_SECS: f64 = 0.003;
/// Release the device after this long without playing.
const IDLE: Duration = Duration::from_secs(3);

/// Give up on a stream after this many errors in a row.
const MAX_ERRORS: u32 = 20;

/// Positions are in frames of the timeline, see [`crate::timeline_rate`].
pub type Region = (f64, f64);

#[derive(Clone, Copy)]
enum Cmd {
    Play { from: f64, region: Region, gen: u64 },
    Region(Region),
    Stop,
}

/// "`frame` is heard at `at`", published by the callback for every buffer.
#[derive(Clone, Copy)]
struct Clock {
    gen: u64,
    frame: f64,
    at: Instant,
    /// Timeline frames covered by this buffer, and played since the last seek.
    len: f64,
    since: f64,
    region: Region,
    repeat: bool,
    ended: bool,
}

struct Shared {
    cmd: Mutex<Option<Cmd>>,
    clock: Mutex<Option<Clock>>,
    error: Mutex<Option<String>>,
    playing: AtomicBool,
    failed: AtomicBool,
    repeat: AtomicBool,
    gain: AtomicU32,
    audible: Vec<AtomicBool>,
    clipped: AtomicU64,
    /// Stream errors since the last buffer that was played.
    errors: AtomicU32,
}

pub struct Engine {
    shared: Arc<Shared>,
    wake: Sender<Option<Sender<()>>>,
    rate: f64,
    gen: u64,
    from: f64,
}

impl Engine {
    pub fn new(tracks: Arc<Vec<Track>>, rate: u32) -> Engine {
        let lanes = tracks.iter().map(|t| t.wav.channels).sum();
        let shared = Arc::new(Shared::new(lanes));
        let (wake, rx) = mpsc::channel::<Option<Sender<()>>>();
        let s = shared.clone();
        std::thread::spawn(move || {
            let mut stream: Option<cpal::Stream> = None;
            let mut idle_since = Instant::now();
            loop {
                match rx.recv_timeout(Duration::from_millis(500)) {
                    Ok(Some(released)) => {
                        stream = None;
                        let _ = released.send(());
                    }
                    Ok(None) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                if s.failed.swap(false, AcqRel) {
                    stream = None;
                }
                if s.playing.load(Acquire) {
                    idle_since = Instant::now();
                    if stream.is_none() {
                        match open(&s, &tracks, rate) {
                            Ok(st) => stream = Some(st),
                            Err(e) => s.fail(format!("cannot play: {e}")),
                        }
                    }
                } else if idle_since.elapsed() > IDLE {
                    stream = None;
                }
            }
        });
        Engine {
            shared,
            wake,
            rate: rate as f64,
            gen: 0,
            from: 0.0,
        }
    }

    pub fn play(&mut self, from: f64, region: Region) {
        self.gen += 1;
        self.from = from;
        *self.shared.cmd.lock().unwrap() = Some(Cmd::Play {
            from,
            region,
            gen: self.gen,
        });
        self.shared.playing.store(true, Release);
        let _ = self.wake.send(None);
    }

    pub fn stop(&mut self) {
        self.shared.playing.store(false, Release);
        *self.shared.cmd.lock().unwrap() = Some(Cmd::Stop);
    }

    /// Close the device now, after letting it play what it already has.
    pub fn release(&self) {
        let latency = self.shared.clock.lock().unwrap().map(|c| c.at);
        if let Some(rest) = latency.and_then(|at| at.checked_duration_since(Instant::now())) {
            std::thread::sleep(rest.min(Duration::from_millis(200)));
        }
        let (tx, rx) = mpsc::channel();
        let _ = self.wake.send(Some(tx));
        let _ = rx.recv_timeout(Duration::from_secs(1));
    }

    /// Change what is being played without interrupting it.
    pub fn set_region(&mut self, new: Region) {
        let mut cmd = self.shared.cmd.lock().unwrap();
        match cmd.as_mut() {
            Some(Cmd::Play { region, .. }) => *region = new,
            _ => *cmd = Some(Cmd::Region(new)),
        }
    }

    pub fn set_repeat(&self, on: bool) {
        self.shared.repeat.store(on, Relaxed);
    }

    pub fn set_gain(&self, gain: f32) {
        self.shared.gain.store(gain.to_bits(), Relaxed);
    }

    pub fn set_audible(&self, lane: usize, on: bool) {
        self.shared.audible[lane].store(on, Relaxed);
    }

    /// Number of output samples so far that were too loud and got clipped.
    pub fn clipped(&self) -> u64 {
        self.shared.clipped.load(Relaxed)
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.error.lock().unwrap().take()
    }

    /// What is being heard right now, and whether playback has run out.
    pub fn position(&self) -> (f64, bool) {
        let clock = *self.shared.clock.lock().unwrap();
        match clock {
            Some(c) if c.gen == self.gen => c.position(Instant::now(), self.rate),
            _ => (self.from, false),
        }
    }
}

impl Shared {
    fn new(lanes: usize) -> Shared {
        Shared {
            cmd: Mutex::new(None),
            clock: Mutex::new(None),
            error: Mutex::new(None),
            playing: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            repeat: AtomicBool::new(false),
            gain: AtomicU32::new(1f32.to_bits()),
            audible: (0..lanes).map(|_| AtomicBool::new(true)).collect(),
            clipped: AtomicU64::new(0),
            errors: AtomicU32::new(0),
        }
    }

    fn fail(&self, e: String) {
        *self.error.lock().unwrap() = Some(e);
        self.playing.store(false, Release);
        self.failed.store(true, Release);
    }
}

impl Clock {
    fn position(&self, now: Instant, rate: f64) -> (f64, bool) {
        let (start, end) = self.region;
        let mut p = if now >= self.at {
            self.frame + ((now - self.at).as_secs_f64() * rate).min(self.len)
        } else {
            // The previous buffer is still being heard.
            let back = ((self.at - now).as_secs_f64() * rate).min(self.since);
            let p = self.frame - back;
            if p < start && self.since > self.frame - start && self.repeat {
                p + (end - start)
            } else {
                p
            }
        };
        if p >= end {
            if self.repeat && !self.ended && end > start {
                p = start + (p - start) % (end - start);
            } else {
                p = end;
            }
        }
        (
            p,
            self.ended && now >= self.at + Duration::from_secs_f64(self.len / rate),
        )
    }
}

fn open(shared: &Arc<Shared>, tracks: &Arc<Vec<Track>>, rate: u32) -> Result<cpal::Stream, String> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no audio output device")?;
    let default = device.default_output_config().map_err(|e| e.to_string())?;
    // Prefer the rate of the files, so nobody has to resample, then stereo,
    // then the most precise sample format.
    let score = |c: &cpal::SupportedStreamConfigRange| {
        let format = match c.sample_format() {
            SampleFormat::F32 => 3,
            SampleFormat::I32 => 2,
            SampleFormat::I16 => 1,
            _ => return None,
        };
        let has_rate = (c.min_sample_rate().0..=c.max_sample_rate().0).contains(&rate);
        let stereo = match c.channels() {
            2 => 2,
            0 | 1 => 0,
            _ => 1,
        };
        Some((has_rate, stereo, format))
    };
    let best = device
        .supported_output_configs()
        .map_err(|e| e.to_string())?
        .filter_map(|c| Some((score(&c)?, c)))
        .max_by_key(|(s, _)| *s)
        .map(|(_, c)| {
            let want = if (c.min_sample_rate().0..=c.max_sample_rate().0).contains(&rate) {
                rate
            } else {
                default
                    .sample_rate()
                    .0
                    .clamp(c.min_sample_rate().0, c.max_sample_rate().0)
            };
            c.with_sample_rate(cpal::SampleRate(want))
        })
        .unwrap_or(default);

    let config = best.config();
    let mixer = Mixer::new(shared.clone(), tracks.clone(), rate, config.sample_rate.0);
    let stream = match best.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, &config, mixer),
        SampleFormat::I32 => build::<i32>(&device, &config, mixer),
        SampleFormat::I16 => build::<i16>(&device, &config, mixer),
        f => return Err(format!("unsupported device sample format {f}")),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn build<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut mixer: Mixer,
) -> Result<cpal::Stream, cpal::BuildStreamError> {
    let channels = config.channels as usize;
    let shared = mixer.shared.clone();
    let mut stereo = Vec::new();
    device.build_output_stream(
        config,
        move |out: &mut [T], info: &cpal::OutputCallbackInfo| {
            mixer.shared.errors.store(0, Relaxed);
            let t = info.timestamp();
            let delay = t.playback.duration_since(&t.callback).unwrap_or_default();
            stereo.resize(out.len() / channels * 2, 0f32);
            mixer.render(&mut stereo, Instant::now() + delay);
            for (frame, s) in out.chunks_exact_mut(channels).zip(stereo.chunks_exact(2)) {
                if channels == 1 {
                    frame[0] = T::from_sample((s[0] + s[1]) * 0.5);
                } else {
                    frame.fill(T::EQUILIBRIUM);
                    frame[0] = T::from_sample(s[0]);
                    frame[1] = T::from_sample(s[1]);
                }
            }
        },
        move |e| {
            // Single errors (an underrun, say) are recovered from. A device that
            // is gone reports errors forever, at full speed, and never plays.
            let lost = matches!(e, cpal::StreamError::DeviceNotAvailable);
            if (lost || shared.errors.fetch_add(1, Relaxed) == MAX_ERRORS)
                && !shared.failed.load(Acquire)
            {
                shared.fail("audio device went away".into());
            }
        },
        None,
    )
}

struct Lane {
    track: usize,
    ch: usize,
    pan: [f32; 2],
    gain: f32,
}

struct Mixer {
    shared: Arc<Shared>,
    tracks: Arc<Vec<Track>>,
    lanes: Vec<Lane>,
    /// One per track: track frames per timeline frame, and how to interpolate.
    sources: Vec<(f64, Option<Sinc>)>,
    out_rate: f64,
    /// Timeline frames per output frame.
    step: f64,
    ramp: f32,
    master: f32,
    active: bool,
    ended: bool,
    pending: Option<Cmd>,
    pos: f64,
    since: f64,
    region: Region,
    gen: u64,
}

impl Mixer {
    fn new(shared: Arc<Shared>, tracks: Arc<Vec<Track>>, rate: u32, out_rate: u32) -> Mixer {
        let mut lanes = Vec::new();
        let mut sources = Vec::new();
        for (i, t) in tracks.iter().enumerate() {
            for ch in 0..t.wav.channels {
                // Start silent and fade in, or every new stream would click.
                lanes.push(Lane {
                    track: i,
                    ch,
                    pan: pan(t.wav.channels, t.wav.mask, ch),
                    gain: 0.0,
                });
            }
            let sinc = (t.wav.rate != out_rate)
                .then(|| Sinc::new((out_rate as f64 / t.wav.rate as f64).min(1.0)));
            sources.push((t.wav.rate as f64 / rate as f64, sinc));
        }
        for (l, a) in lanes.iter_mut().zip(&shared.audible) {
            l.gain = a.load(Relaxed) as u8 as f32;
        }
        Mixer {
            shared,
            tracks,
            lanes,
            sources,
            out_rate: out_rate as f64,
            step: rate as f64 / out_rate as f64,
            ramp: (1.0 / (FADE_SECS * out_rate as f64)) as f32,
            master: 0.0,
            active: false,
            ended: false,
            pending: None,
            pos: 0.0,
            since: 0.0,
            region: (0.0, 0.0),
            gen: 0,
        }
    }

    /// Fill `out` (interleaved stereo). Its first frame is heard at `at`.
    fn render(&mut self, out: &mut [f32], at: Instant) {
        // Never wait for the UI here: if it holds the lock, look again next time.
        if let Ok(mut c) = self.shared.cmd.try_lock() {
            match c.take() {
                Some(Cmd::Region(r)) => match &mut self.pending {
                    Some(Cmd::Play { region, .. }) => *region = r,
                    _ => self.region = r,
                },
                Some(c) => self.pending = Some(c),
                None => {}
            }
        }
        let repeat = self.shared.repeat.load(Relaxed);
        let gain = f32::from_bits(self.shared.gain.load(Relaxed));
        let frames = out.len() / 2;
        let mut mark = (0, self.pos, self.since);
        let mut clipped = 0;
        let mut played = self.active;

        for (i, o) in out.chunks_exact_mut(2).enumerate() {
            o.fill(0.0);
            if let Some(cmd) = self.pending {
                self.master -= self.ramp;
                if self.master <= 0.0 || !self.active {
                    self.pending = None;
                    self.master = 0.0;
                    self.active = false;
                    if let Cmd::Play { from, region, gen } = cmd {
                        (self.pos, self.region, self.gen) = (from, region, gen);
                        self.since = 0.0;
                        self.active = true;
                        self.ended = false;
                        played = true;
                        mark = (i, self.pos, 0.0);
                    }
                }
            } else if self.active {
                self.master = (self.master + self.ramp).min(1.0);
            }
            if !self.active {
                continue;
            }
            let (start, end) = self.region;
            if self.pos >= end {
                if repeat && end > start {
                    self.pos = start + (self.pos - end) % (end - start);
                } else {
                    self.active = false;
                    self.ended = true;
                    self.master = 0.0;
                    continue;
                }
            }
            let mut level = self.master * gain;
            if !repeat {
                let left = ((end - self.pos) / self.step) as f32 * self.ramp;
                level *= left.min(1.0);
            }
            self.mix(o);
            for v in o.iter_mut() {
                *v *= level;
                clipped += (v.abs() > 1.0) as u64;
                *v = v.clamp(-1.0, 1.0);
            }
            self.pos += self.step;
            self.since += self.step;
        }
        if clipped > 0 {
            self.shared.clipped.fetch_add(clipped, Relaxed);
        }
        // Silence after the end must not postpone the end.
        if !played {
            return;
        }
        if let Ok(mut c) = self.shared.clock.try_lock() {
            let (offset, frame, since) = mark;
            // At the end, count only what was still played of this buffer.
            let len = if self.active {
                (frames - offset) as f64 * self.step
            } else {
                self.since - since
            };
            *c = Some(Clock {
                gen: self.gen,
                frame,
                at: at + Duration::from_secs_f64(offset as f64 / self.out_rate),
                len,
                since,
                region: self.region,
                repeat,
                ended: self.ended,
            });
        }
    }

    #[inline]
    fn mix(&mut self, o: &mut [f32]) {
        for (lane, audible) in self.lanes.iter_mut().zip(&self.shared.audible) {
            let target = audible.load(Relaxed) as u8 as f32;
            if lane.gain != target {
                let d = (target - lane.gain).clamp(-self.ramp, self.ramp);
                lane.gain += d;
            }
            if lane.gain == 0.0 {
                continue;
            }
            let wav = &self.tracks[lane.track].wav;
            let (ratio, sinc) = &self.sources[lane.track];
            let v = match sinc {
                None => wav.sample(self.pos.round() as i64, lane.ch),
                Some(s) => s.at(self.pos * ratio, |f| wav.sample(f, lane.ch)),
            } * lane.gain;
            o[0] += v * lane.pan[0];
            o[1] += v * lane.pan[1];
        }
    }
}

/// Where a channel goes in the stereo mix.
fn pan(channels: usize, mask: u32, ch: usize) -> [f32; 2] {
    const LEFT: u32 = 0x1 | 0x10 | 0x40 | 0x200 | 0x1000 | 0x8000;
    const RIGHT: u32 = 0x2 | 0x20 | 0x80 | 0x400 | 0x4000 | 0x20000;
    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match channels {
        1 => return [1.0, 1.0],
        2 => return if ch == 0 { [1.0, 0.0] } else { [0.0, 1.0] },
        _ => {}
    }
    // The channels are stored in the order of the bits set in the mask.
    let speaker = (0..32)
        .map(|b| 1u32 << b)
        .filter(|b| mask & b != 0)
        .nth(ch)
        .unwrap_or(0);
    match speaker {
        s if s & LEFT != 0 => [1.0, 0.0],
        s if s & RIGHT != 0 => [0.0, 1.0],
        _ => [HALF, HALF],
    }
}

/// Windowed-sinc interpolation for files whose rate is not the device's.
struct Sinc {
    half: i64,
    table: Vec<f32>,
}

const ZEROS: f64 = 16.0;
const PHASES: usize = 512;

impl Sinc {
    /// `cutoff` is relative to the Nyquist frequency of the file.
    fn new(cutoff: f64) -> Sinc {
        let cutoff = cutoff * 0.95;
        let half = (ZEROS / cutoff).ceil() as i64;
        let n = half as usize * PHASES + 2;
        let table = (0..n)
            .map(|i| {
                let x = i as f64 / PHASES as f64;
                let w = (x / half as f64).min(1.0);
                let blackman = 0.42 + 0.5 * (PI * w).cos() + 0.08 * (2.0 * PI * w).cos();
                let a = PI * x * cutoff;
                let sinc = if x == 0.0 { 1.0 } else { a.sin() / a };
                (sinc * cutoff * blackman) as f32
            })
            .collect();
        Sinc { half, table }
    }

    #[inline]
    fn at(&self, pos: f64, sample: impl Fn(i64) -> f32) -> f32 {
        let base = pos.floor() as i64;
        let mut sum = 0.0;
        for f in base - self.half + 1..=base + self.half {
            let x = (pos - f as f64).abs() * PHASES as f64;
            let i = x as usize;
            let t = (x - i as f64) as f32;
            sum += sample(f) * (self.table[i] + (self.table[i + 1] - self.table[i]) * t);
        }
        sum
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{peaks::Peaks, wav::tests::wav_i16};

    fn track(ch: u16, rate: u32, s: &[i16]) -> Track {
        let wav = wav_i16(ch, rate, s);
        Track {
            name: "t".into(),
            peaks: Peaks::new(&wav),
            wav,
            origin: None,
        }
    }

    fn mixer(tracks: Vec<Track>, rate: u32, out: u32) -> Mixer {
        let n = tracks.iter().map(|t| t.wav.channels).sum();
        Mixer::new(Arc::new(Shared::new(n)), Arc::new(tracks), rate, out)
    }

    fn play(m: &Mixer, from: f64, region: Region) {
        *m.shared.cmd.lock().unwrap() = Some(Cmd::Play {
            from,
            region,
            gen: 1,
        });
    }

    fn render(m: &mut Mixer, frames: usize) -> Vec<f32> {
        let mut out = vec![9.0; frames * 2];
        for b in out.chunks_mut(128) {
            m.render(b, Instant::now());
        }
        out
    }

    #[test]
    fn plays_exact_samples_then_ends() {
        let s: Vec<i16> = (0..4000).map(|i| (i * 7 % 20000) as i16).collect();
        let mut m = mixer(vec![track(2, 48000, &s)], 48000, 48000);
        play(&m, 100.0, (100.0, 1100.0));
        let out = render(&mut m, 1200);
        // Skip the fades at both ends.
        for i in 150..850 {
            assert_eq!(out[i * 2], s[(100 + i) * 2] as f32 / 32768.0, "frame {i}");
            assert_eq!(out[i * 2 + 1], s[(100 + i) * 2 + 1] as f32 / 32768.0);
        }
        assert!(out[2000..].iter().all(|v| *v == 0.0));
        assert!(m.ended);
    }

    #[test]
    fn repeats_without_a_gap() {
        let s: Vec<i16> = (0..3000).map(|i| i as i16).collect();
        let mut m = mixer(vec![track(1, 48000, &s)], 48000, 48000);
        m.shared.repeat.store(true, Relaxed);
        play(&m, 1500.0, (1000.0, 2000.0));
        let out = render(&mut m, 4000);
        for i in 150..4000 {
            let want = 1000 + (500 + i) % 1000;
            assert_eq!(out[i * 2], want as f32 / 32768.0, "frame {i}");
        }
        assert!(!m.ended);
    }

    #[test]
    fn mute_fades_and_silences() {
        let mut m = mixer(vec![track(2, 48000, &[16384; 20000])], 48000, 48000);
        play(&m, 0.0, (0.0, 10000.0));
        render(&mut m, 512);
        m.shared.audible[0].store(false, Relaxed);
        let out = render(&mut m, 512);
        for w in out.chunks(2).collect::<Vec<_>>().windows(2) {
            assert!((w[0][0] - w[1][0]).abs() < 0.01, "click");
        }
        assert_eq!(&out[1000..1002], &[0.0, 0.5]);
    }

    #[test]
    fn resamples_a_sine_accurately() {
        for (from, to) in [(44100u32, 48000u32), (48000, 44100), (96000, 44100)] {
            let w = 2.0 * PI * 1000.0;
            let s: Vec<i16> = (0..from)
                .map(|i| ((w * i as f64 / from as f64).sin() * 16000.0) as i16)
                .collect();
            let mut m = mixer(vec![track(1, from, &s)], from, to);
            play(&m, 0.0, (0.0, from as f64));
            let out = render(&mut m, to as usize / 2);
            for i in 1000..to as usize / 2 {
                let want = (w * i as f64 / to as f64).sin() * 16000.0 / 32768.0;
                assert!(
                    (out[i * 2] as f64 - want).abs() < 2e-3,
                    "{from}->{to} at {i}"
                );
            }
        }
    }

    #[test]
    fn clock_follows_latency_repeat_and_end() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let c = Clock {
            gen: 1,
            frame: 1000.0,
            at: t + ms(100),
            len: 100.0,
            since: 50.0,
            region: (980.0, 1050.0),
            repeat: true,
            ended: false,
        };
        // 1000 frames/s, so a millisecond is a frame.
        assert_eq!(c.position(t + ms(110), 1000.0).0.round(), 1010.0);
        assert_eq!(c.position(t + ms(90), 1000.0).0.round(), 990.0);
        assert_eq!(c.position(t + ms(70), 1000.0).0.round(), 1040.0); // before the wrap
        assert_eq!(c.position(t + ms(160), 1000.0).0.round(), 990.0); // after the next
        let e = Clock {
            repeat: false,
            ended: true,
            len: 50.0,
            ..c
        };
        assert!(!e.position(t + ms(140), 1000.0).1);
        assert_eq!(e.position(t + ms(151), 1000.0), (1050.0, true));
    }

    #[test]
    fn end_is_reached_despite_latency() {
        for frames in [1000, 1024] {
            let mut m = mixer(vec![track(1, 1000, &[1; 5000])], 1000, 1000);
            play(&m, 0.0, (0.0, frames as f64));
            let t = Instant::now();
            let ms = Duration::from_millis;
            // A frame per millisecond, heard 100 ms after it is rendered.
            for i in 0..20 {
                m.render(&mut [0.0; 128], t + ms(i * 64 + 100));
            }
            let clock = m.shared.clock.lock().unwrap().unwrap();
            assert!(!clock.position(t + ms(frames + 95), 1000.0).1);
            assert!(clock.position(t + ms(frames + 105), 1000.0).1, "{frames}");
        }
    }

    #[test]
    fn pans_by_speaker() {
        assert_eq!(pan(6, 0x3f, 0), [1.0, 0.0]);
        assert_eq!(pan(6, 0x3f, 5), [0.0, 1.0]);
        assert_eq!(pan(6, 0x3f, 2), pan(8, 0, 3));
    }
}
