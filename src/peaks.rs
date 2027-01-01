//! Min/max overview of a track, built in the background, one chunk at a time.

use crate::wav::Wav;
use std::sync::{
    atomic::{AtomicUsize, Ordering::*},
    OnceLock,
};

/// Frames per bin of the finest level. Below this the samples are read directly.
pub const BASE: u64 = 128;
/// Each level is this much coarser than the one before.
const FACTOR: u64 = 4;
const LEVELS: u32 = 6;
/// The coarsest level has one bin per chunk, so chunks never depend on each other.
const CHUNK: u64 = BASE * FACTOR.pow(LEVELS - 1);

pub type MinMax = (f32, f32);
pub const EMPTY: MinMax = (f32::INFINITY, f32::NEG_INFINITY);

#[inline]
pub fn join(a: MinMax, b: MinMax) -> MinMax {
    (a.0.min(b.0), a.1.max(b.1))
}

/// `levels[level][bin * channels + ch]`
struct Chunk {
    levels: Vec<Vec<MinMax>>,
}

pub struct Peaks {
    channels: usize,
    chunks: Vec<OnceLock<Chunk>>,
    next: AtomicUsize,
    done: AtomicUsize,
}

impl Peaks {
    pub fn new(wav: &Wav) -> Peaks {
        let n = wav.frames.div_ceil(CHUNK) as usize;
        Peaks {
            channels: wav.channels,
            chunks: (0..n).map(|_| OnceLock::new()).collect(),
            next: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
        }
    }

    pub fn complete(&self) -> bool {
        self.done.load(Acquire) == self.chunks.len()
    }

    pub fn progress(&self) -> (usize, usize) {
        (self.done.load(Acquire), self.chunks.len())
    }

    /// Build chunks until none are left. Any number of threads may call this.
    pub fn work(&self, wav: &Wav) {
        loop {
            let i = self.next.fetch_add(1, Relaxed);
            if i >= self.chunks.len() {
                return;
            }
            let _ = self.chunks[i].set(build(wav, i as u64 * CHUNK));
            self.done.fetch_add(1, Release);
        }
    }

    /// Min/max of channel `ch` over about `[from, to)`, rounded outwards to
    /// whole bins. `None` if nothing in that range has been built yet.
    pub fn query(&self, ch: usize, from: u64, to: u64) -> Option<MinMax> {
        let mut level = 0;
        while level + 1 < LEVELS && BASE * FACTOR.pow(level + 1) <= to.saturating_sub(from) {
            level += 1;
        }
        let bin = BASE * FACTOR.pow(level);
        let per_chunk = CHUNK / bin;
        let mut acc = EMPTY;
        for b in from / bin..to.div_ceil(bin).max(from / bin + 1) {
            let chunk = self
                .chunks
                .get((b / per_chunk) as usize)
                .and_then(|c| c.get());
            let Some(chunk) = chunk else { continue };
            let i = (b % per_chunk) as usize * self.channels + ch;
            if let Some(&p) = chunk.levels[level as usize].get(i) {
                acc = join(acc, p);
            }
        }
        (acc.0 <= acc.1).then_some(acc)
    }
}

fn build(wav: &Wav, start: u64) -> Chunk {
    let nch = wav.channels;
    let end = (start + CHUNK).min(wav.frames);
    let bins = (end - start).div_ceil(BASE) as usize;
    let mut base = vec![EMPTY; bins * nch];
    for ch in 0..nch {
        for b in 0..bins {
            let from = start + b as u64 * BASE;
            let (mut lo, mut hi) = EMPTY;
            wav.for_each(from..(from + BASE).min(end), ch, |v| {
                lo = if v < lo { v } else { lo };
                hi = if v > hi { v } else { hi };
            });
            base[b * nch + ch] = (lo, hi);
        }
    }
    let mut levels = vec![base];
    for _ in 1..LEVELS {
        let prev = levels.last().unwrap();
        let bins = (prev.len() / nch).div_ceil(FACTOR as usize);
        let mut next = vec![EMPTY; bins * nch];
        for (i, &p) in prev.iter().enumerate() {
            let slot = &mut next[i / nch / FACTOR as usize * nch + i % nch];
            *slot = join(*slot, p);
        }
        levels.push(next);
    }
    Chunk { levels }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wav::tests::wav_i16;

    #[test]
    fn matches_brute_force_at_every_zoom() {
        let n = CHUNK as usize * 2 + 777;
        let mut x = 1u32;
        let s: Vec<i16> = (0..n * 2)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                ((x >> 16) as i16) / (1 + (x & 255) as i16)
            })
            .collect();
        let w = wav_i16(2, 48000, &s);
        let p = Peaks::new(&w);
        assert_eq!(p.query(0, 0, 1000), None);
        p.work(&w);
        assert!(p.complete());
        for level in 0..LEVELS {
            let bin = BASE * FACTOR.pow(level);
            for ch in 0..2 {
                // Aligned to bins, so the answer has to be exact.
                for from in [0, bin, CHUNK - bin, CHUNK, 2 * CHUNK] {
                    let to = (from + 3 * bin).min(w.frames);
                    let mut want = EMPTY;
                    for f in from..to {
                        let v = w.sample(f as i64, ch);
                        want = join(want, (v, v));
                    }
                    assert_eq!(
                        p.query(ch, from, from + 3 * bin),
                        Some(want),
                        "bin {bin} from {from}"
                    );
                }
            }
        }
        assert_eq!(p.query(0, w.frames + CHUNK, w.frames + 2 * CHUNK), None);
    }
}
