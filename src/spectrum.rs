//! Spectrogram columns: computed in the background for what is on screen, and cached.

use crate::{wav::Wav, Track};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    f64::consts::PI,
    sync::{
        atomic::{AtomicBool, Ordering::*},
        Arc, Condvar, Mutex,
    },
};

/// Levels are stored in half decibels above this.
const FLOOR_DB: f32 = -120.0;
/// Zoomed out, a column covers more audio than can be analysed quickly.
/// This many windows spread over it have to do.
const MAX_WINDOWS: usize = 8;
const CACHE_BYTES: usize = 64 << 20;

/// Level of each frequency bin, from 0 Hz to half the sample rate inclusive.
pub type Column = Arc<[u8]>;

pub fn decibel(level: f32) -> f32 {
    level / 2.0 + FLOOR_DB
}

/// One terminal column of one channel. Column `k` covers the timeline from
/// `k * width` to `(k + 1) * width`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Key {
    pub track: usize,
    pub ch: usize,
    pub k: i64,
}

#[derive(Default)]
struct State {
    /// Timeline frames per column.
    width: f64,
    done: HashMap<Key, Column>,
    bytes: usize,
    /// From the previous zoom level, shown until the new ones are ready.
    old_width: f64,
    old: HashMap<Key, Column>,
    jobs: VecDeque<Key>,
    running: HashSet<Key>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    work: Condvar,
    fresh: AtomicBool,
}

pub struct Spectrum {
    shared: Arc<Shared>,
    tracks: Arc<Vec<Track>>,
    rate: f64,
    started: bool,
}

impl Spectrum {
    pub fn new(tracks: Arc<Vec<Track>>, rate: f64) -> Spectrum {
        Spectrum {
            shared: Arc::default(),
            tracks,
            rate,
            started: false,
        }
    }

    /// Say which columns are needed, most urgent first. Replaces the previous wishes.
    pub fn request(&mut self, width: f64, wanted: &[Key]) {
        if !self.started {
            self.started = true;
            let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
            for _ in 0..(cores / 2).clamp(1, 4) {
                let (shared, tracks, rate) = (self.shared.clone(), self.tracks.clone(), self.rate);
                std::thread::spawn(move || work(&shared, &tracks, rate));
            }
        }
        let mut guard = self.shared.state.lock().unwrap();
        let s = &mut *guard;
        if s.width != width {
            if !s.done.is_empty() {
                s.old = std::mem::take(&mut s.done);
                s.old_width = s.width;
            }
            s.bytes = 0;
            s.width = width;
            s.running.clear();
        }
        if s.bytes > CACHE_BYTES {
            let keep: HashSet<_> = wanted.iter().collect();
            s.done.retain(|k, _| keep.contains(k));
            s.bytes = s.done.values().map(|c| c.len()).sum();
        }
        s.jobs.clear();
        let missing = wanted
            .iter()
            .filter(|k| !s.done.contains_key(k) && !s.running.contains(k));
        s.jobs.extend(missing);
        if !s.jobs.is_empty() {
            self.shared.work.notify_all();
        }
    }

    pub fn columns(
        &self,
        track: usize,
        ch: usize,
        ks: std::ops::Range<i64>,
    ) -> Vec<Option<Column>> {
        let s = self.shared.state.lock().unwrap();
        ks.map(|k| {
            s.done.get(&Key { track, ch, k }).or_else(|| {
                let k = ((k as f64 + 0.5) * s.width / s.old_width).floor() as i64;
                s.old.get(&Key { track, ch, k })
            })
        })
        .map(|c| c.cloned())
        .collect()
    }

    /// Whether there are, or will be, columns that `take_fresh` has not reported.
    pub fn pending(&self) -> bool {
        let s = self.shared.state.lock().unwrap();
        // Workers set `fresh` while holding the lock, so none can slip through.
        !(s.jobs.is_empty() && s.running.is_empty()) || self.shared.fresh.load(Acquire)
    }

    /// Whether any were finished since the last call.
    pub fn take_fresh(&self) -> bool {
        self.shared.fresh.swap(false, AcqRel)
    }
}

fn work(shared: &Shared, tracks: &[Track], rate: f64) {
    let mut plans: HashMap<usize, Plan> = HashMap::new();
    let mut guard = shared.state.lock().unwrap();
    loop {
        let Some(key) = guard.jobs.pop_front() else {
            guard = shared.work.wait(guard).unwrap();
            continue;
        };
        guard.running.insert(key);
        let width = guard.width;
        drop(guard);

        let wav = &tracks[key.track].wav;
        let frames = width * wav.rate as f64 / rate;
        let n = window_size(wav.rate, frames);
        let plan = plans.entry(n).or_insert_with(|| Plan::new(n));
        let column: Column = plan
            .column(wav, key.ch, key.k as f64 * frames, frames)
            .into();

        guard = shared.state.lock().unwrap();
        // The zoom may have changed in the meantime.
        if guard.width == width {
            guard.running.remove(&key);
            guard.bytes += column.len();
            guard.done.insert(key, column);
            shared.fresh.store(true, Release);
        }
    }
}

/// Long windows tell close tones apart, short ones close moments. Zooming in
/// means the moments matter.
fn window_size(rate: u32, frames: f64) -> usize {
    // About 85 ms at most.
    let longest = ((rate as f64 * 0.064) as usize)
        .next_power_of_two()
        .max(256);
    ((frames * 4.0) as usize)
        .next_power_of_two()
        .clamp(longest / 4, longest)
}

/// Everything about a transform of one size that can be prepared.
struct Plan {
    n: usize,
    window: Vec<f32>,
    twiddle: Vec<(f32, f32)>,
    swap: Vec<u32>,
    buf: Vec<(f32, f32)>,
}

impl Plan {
    fn new(n: usize) -> Plan {
        let angle = |i: usize| 2.0 * PI * i as f64 / n as f64;
        let bits = n.trailing_zeros();
        Plan {
            n,
            // Hann. Scaled so that a full-scale sine comes out as 1.
            window: (0..n)
                .map(|i| ((1.0 - angle(i).cos()) * 2.0 / n as f64) as f32)
                .collect(),
            twiddle: (0..n / 2)
                .map(|i| (angle(i).cos() as f32, -angle(i).sin() as f32))
                .collect(),
            swap: (0..n as u32)
                .map(|i| i.reverse_bits() >> (32 - bits))
                .collect(),
            buf: vec![(0.0, 0.0); n],
        }
    }

    /// The loudest each frequency gets within `frames` frames after `start`.
    fn column(&mut self, wav: &Wav, ch: usize, start: f64, frames: f64) -> Vec<u8> {
        let n = self.n;
        let count = ((frames / (n as f64 / 2.0)).ceil() as usize).clamp(1, MAX_WINDOWS);
        let first = |i: usize| {
            let centre = start + frames * (i as f64 + 0.5) / count as f64;
            centre.round() as i64 - n as i64 / 2
        };
        let mut power = vec![0f32; n / 2 + 1];
        for i in (0..count).step_by(2) {
            // The input is real, so the imaginary part can carry a second window.
            let (a, b) = (first(i), (i + 1 < count).then(|| first(i + 1)));
            for j in 0..n {
                let w = self.window[j];
                let im = b.map_or(0.0, |b| wav.sample(b + j as i64, ch) * w);
                self.buf[self.swap[j] as usize] = (wav.sample(a + j as i64, ch) * w, im);
            }
            self.transform();
            for (k, p) in power.iter_mut().enumerate() {
                let (z, y) = (self.buf[k], self.buf[(n - k) % n]);
                let sq = |a: f32, b: f32| (a * a + b * b) / 4.0;
                *p = p
                    .max(sq(z.0 + y.0, z.1 - y.1))
                    .max(sq(z.1 + y.1, z.0 - y.0));
            }
        }
        power
            .iter()
            .map(|p| {
                ((10.0 * p.max(1e-20).log10() - FLOOR_DB) * 2.0)
                    .round()
                    .clamp(0.0, 255.0) as u8
            })
            .collect()
    }

    /// In-place radix-2 FFT of `buf`, which is in bit-reversed order.
    fn transform(&mut self) {
        let mut half = 1;
        while half < self.n {
            let stride = self.n / (2 * half);
            for block in self.buf.chunks_exact_mut(2 * half) {
                let (lo, hi) = block.split_at_mut(half);
                for (i, (a, b)) in lo.iter_mut().zip(hi).enumerate() {
                    let (c, s) = self.twiddle[i * stride];
                    let t = (b.0 * c - b.1 * s, b.0 * s + b.1 * c);
                    *b = (a.0 - t.0, a.1 - t.1);
                    *a = (a.0 + t.0, a.1 + t.1);
                }
            }
            half *= 2;
        }
    }
}

/// How pixels, counted from the bottom, map to frequencies.
#[derive(Clone, Copy, Debug)]
pub struct Axis {
    pub log: bool,
    pub nyquist: f64,
    pub pixels: usize,
}

impl Axis {
    fn lowest(&self) -> f64 {
        40f64.min(self.nyquist / 50.0)
    }

    /// Frequency at a height in pixels.
    pub fn freq(&self, y: f64) -> f64 {
        let t = y / self.pixels as f64;
        if self.log {
            self.lowest() * (self.nyquist / self.lowest()).powf(t)
        } else {
            self.nyquist * t
        }
    }

    /// Height in pixels of a frequency.
    pub fn height(&self, f: f64) -> f64 {
        let t = if self.log {
            (f / self.lowest()).ln() / (self.nyquist / self.lowest()).ln()
        } else {
            f / self.nyquist
        };
        t * self.pixels as f64
    }

    /// For each pixel: first and last bin inside it, and where its centre is.
    pub fn bands(&self, bins: usize) -> Vec<(usize, usize, f32)> {
        let bin = |y: f64| self.freq(y) / self.nyquist * (bins - 1) as f64;
        (0..self.pixels)
            .map(|p| {
                let (a, b) = (bin(p as f64), bin(p as f64 + 1.0));
                (
                    a.ceil() as usize,
                    (b.ceil() as usize).min(bins),
                    bin(p as f64 + 0.5) as f32,
                )
            })
            .collect()
    }

    /// Frequencies worth labelling, most important first.
    pub fn labels(&self) -> Vec<f64> {
        if self.log {
            [1.0, 5.0, 2.0]
                .into_iter()
                .flat_map(|m| (1..6).map(move |e| m * 10f64.powi(e)))
                .filter(|f| *f > self.lowest() && *f < self.nyquist)
                .collect()
        } else {
            // At most one label for every three rows.
            let min = self.nyquist * 6.0 / self.pixels as f64;
            let step = (0..6)
                .flat_map(|e| [1.0, 2.0, 5.0].map(|m| m * 10f64.powi(e)))
                .find(|s| *s >= min)
                .unwrap_or(1e6);
            (1..)
                .map(|i| i as f64 * step)
                .take_while(|f| *f < self.nyquist)
                .collect()
        }
    }
}

/// The loudest level in a band; between bins where it is narrower than one.
pub fn level(column: &[u8], (from, to, centre): (usize, usize, f32)) -> f32 {
    let i = (centre as usize).min(column.len() - 1);
    let (a, b) = (
        column[i] as f32,
        column[(i + 1).min(column.len() - 1)] as f32,
    );
    let between = a + (b - a) * (centre - i as f32).clamp(0.0, 1.0);
    column
        .get(from..to)
        .unwrap_or(&[])
        .iter()
        .fold(between, |m, &v| m.max(v as f32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wav::tests::wav_i16;

    fn sine(freq: f64, rate: u32, amp: f64, n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| ((2.0 * PI * freq * i as f64 / rate as f64).sin() * amp * 32767.0) as i16)
            .collect()
    }

    #[test]
    fn finds_frequency_and_level() {
        for (freq, amp, db) in [(1500.0, 1.0, 0.0), (6000.0, 0.1, -20.0)] {
            let w = wav_i16(1, 48000, &sine(freq, 48000, amp, 96000));
            for frames in [10.0, 3000.0, 20000.0] {
                let n = window_size(48000, frames);
                let c = Plan::new(n).column(&w, 0, 30000.0, frames);
                let (i, &v) = c.iter().enumerate().max_by_key(|(_, v)| **v).unwrap();
                let found = i as f64 * 48000.0 / n as f64;
                assert!(
                    (found - freq).abs() <= 48000.0 / n as f64,
                    "{found} for {freq}"
                );
                assert!(
                    (decibel(v as f32) - db).abs() < 1.0,
                    "{} dB for {db}",
                    decibel(v as f32)
                );
                // Far away there is next to nothing.
                assert!(decibel(c[n / 4 + n / 8] as f32) < -75.0);
            }
        }
    }

    #[test]
    fn transform_matches_definition() {
        let s: Vec<i16> = (0..64)
            .map(|i| ((i * i * 977) % 30011) as i16 - 15000)
            .collect();
        let w = wav_i16(1, 8000, &s);
        let mut p = Plan::new(64);
        let got = p.column(&w, 0, 0.0, 64.0);
        // Two windows, centred at 16 and 48: the loudest of both counts.
        for (k, g) in got.iter().enumerate() {
            let mag = |first: i64| {
                let (mut re, mut im) = (0.0, 0.0);
                for j in 0..64 {
                    let v = (w.sample(first + j, 0) * p.window[j as usize]) as f64;
                    let a = -2.0 * PI * (k as i64 * j) as f64 / 64.0;
                    re += v * a.cos();
                    im += v * a.sin();
                }
                20.0 * re.hypot(im).log10()
            };
            let want = mag(-16).max(mag(16));
            assert!(
                (decibel(*g as f32) as f64 - want).abs() < 0.5,
                "bin {k}: {want}"
            );
        }
    }

    #[test]
    fn axis_covers_every_bin_once() {
        for log in [false, true] {
            let a = Axis {
                log,
                nyquist: 24000.0,
                pixels: 20,
            };
            let bands = a.bands(2049);
            assert!(bands.windows(2).all(|w| w[0].1 == w[1].0));
            assert!((a.height(a.freq(7.0)) - 7.0).abs() < 1e-9);
            assert!(a.labels().contains(&10000.0));
        }
    }

    #[test]
    fn silence_and_tiny_files_are_fine() {
        let w = wav_i16(1, 48000, &[0]);
        assert!(Plan::new(1024)
            .column(&w, 0, -5000.0, 1e6)
            .iter()
            .all(|v| *v == 0));
    }
}
