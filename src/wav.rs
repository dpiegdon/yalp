//! Memory-mapped WAV / RF64 reader with random access to samples.

use memmap2::{Advice, Mmap};
use std::{fs::File, ops::Range, path::Path};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    U8,
    I16,
    I24,
    I32,
    F32,
    F64,
}

impl Format {
    pub fn bytes(self) -> usize {
        match self {
            Format::U8 => 1,
            Format::I16 => 2,
            Format::I24 => 3,
            Format::I32 | Format::F32 => 4,
            Format::F64 => 8,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Format::U8 => "8 bit",
            Format::I16 => "16 bit",
            Format::I24 => "24 bit",
            Format::I32 => "32 bit",
            Format::F32 => "32 bit float",
            Format::F64 => "64 bit float",
        }
    }
}

/// A sample exactly as stored in the file (8-bit is shown signed).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Raw {
    Int(i32),
    Float(f64),
}

impl std::fmt::Display for Raw {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Raw::Int(v) => write!(f, "{v}"),
            Raw::Float(v) => write!(f, "{v:.6}"),
        }
    }
}

#[derive(Debug)]
pub enum WavError {
    Io(std::io::Error),
    /// Not a WAV, or a WAV holding something other than plain PCM/float.
    /// A converter may still be able to read it.
    Unsupported(String),
}

impl From<std::io::Error> for WavError {
    fn from(e: std::io::Error) -> Self {
        WavError::Io(e)
    }
}

#[derive(Debug)]
pub struct Wav {
    map: Mmap,
    data: Range<usize>,
    pub format: Format,
    pub channels: usize,
    pub rate: u32,
    pub frames: u64,
    /// Speaker mask from WAVE_FORMAT_EXTENSIBLE, 0 if unknown.
    pub mask: u32,
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

impl Wav {
    pub fn open(path: &Path) -> Result<Wav, WavError> {
        let bad = |m: &str| WavError::Unsupported(m.to_string());
        let file = File::open(path)?;
        let meta = file.metadata()?;
        if meta.is_dir() {
            return Err(WavError::Io(std::io::Error::other("is a directory")));
        }
        if meta.len() < 12 {
            return Err(bad("not a WAV file"));
        }
        // SAFETY: the mapping is only read. Truncating the file while it is
        // open would fault, which is the usual trade-off of mapping files.
        let map = unsafe { Mmap::map(&file)? };
        let b: &[u8] = &map;
        let rf64 = &b[0..4] == b"RF64" || &b[0..4] == b"BW64";
        if !(rf64 || &b[0..4] == b"RIFF") || &b[8..12] != b"WAVE" {
            return Err(bad("not a WAV file"));
        }

        let mut pos = 12usize;
        let mut ds64_data = None;
        let mut fmt = None;
        let mut data = None;
        while pos + 8 <= b.len() {
            let id = &b[pos..pos + 4];
            let size = u32_at(b, pos + 4);
            let body = pos + 8;
            let avail = b.len() - body;
            match id {
                b"ds64" if avail >= 16 => ds64_data = Some(u64_at(b, body + 8)),
                b"fmt " if size >= 16 && avail >= size as usize => {
                    let mut tag = u16_at(b, body);
                    let mut mask = 0;
                    if tag == 0xFFFE && size >= 40 {
                        mask = u32_at(b, body + 20);
                        tag = u16_at(b, body + 24);
                    }
                    fmt = Some((
                        tag,
                        u16_at(b, body + 2) as usize,
                        u32_at(b, body + 4),
                        u16_at(b, body + 12) as usize,
                        u16_at(b, body + 14),
                        mask,
                    ));
                }
                b"data" => {
                    let mut len = size as u64;
                    if size == u32::MAX {
                        len = ds64_data.unwrap_or(u64::MAX);
                    } else if size == 0 {
                        // Written by a tool that streamed and never came back
                        // to fill in the size: take what is there.
                        len = u64::MAX;
                    }
                    data = Some(body..body + len.min(avail as u64) as usize);
                    if fmt.is_some() {
                        break;
                    }
                }
                _ => {}
            }
            let step = size as usize + (size as usize & 1);
            match body.checked_add(step) {
                Some(p) => pos = p,
                None => break,
            }
        }

        let (tag, channels, rate, align, bits, mask) = fmt.ok_or_else(|| bad("no fmt chunk"))?;
        let data = data.ok_or_else(|| bad("no data chunk"))?;
        let format = match (tag, bits) {
            (1, 8) => Format::U8,
            (1, 16) => Format::I16,
            (1, 24) => Format::I24,
            (1, 32) => Format::I32,
            (3, 32) => Format::F32,
            (3, 64) => Format::F64,
            _ => {
                return Err(WavError::Unsupported(format!(
                    "WAV codec {tag:#x}, {bits} bit"
                )))
            }
        };
        if channels == 0 || rate == 0 || align != channels * format.bytes() {
            return Err(bad("inconsistent WAV header"));
        }
        let frames = (data.len() / align) as u64;
        Ok(Wav {
            map,
            data,
            format,
            channels,
            rate,
            frames,
            mask,
        })
    }

    pub fn bitrate(&self) -> u64 {
        self.rate as u64 * self.channels as u64 * self.format.bytes() as u64 * 8
    }

    fn bytes_at(&self, frame: u64, ch: usize) -> &[u8] {
        let n = self.format.bytes();
        let o = self.data.start + (frame as usize * self.channels + ch) * n;
        &self.map[o..o + n]
    }

    /// Exact stored value, `None` outside the file.
    pub fn raw(&self, frame: u64, ch: usize) -> Option<Raw> {
        if frame >= self.frames || ch >= self.channels {
            return None;
        }
        let b = self.bytes_at(frame, ch);
        Some(match self.format {
            Format::U8 => Raw::Int(b[0] as i32 - 128),
            Format::I16 => Raw::Int(i16::from_le_bytes([b[0], b[1]]) as i32),
            Format::I24 => Raw::Int(i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8),
            Format::I32 => Raw::Int(i32::from_le_bytes(b.try_into().unwrap())),
            Format::F32 => Raw::Float(f32::from_le_bytes(b.try_into().unwrap()) as f64),
            Format::F64 => Raw::Float(f64::from_le_bytes(b.try_into().unwrap())),
        })
    }

    /// Sample scaled to -1..1; silence outside the file.
    #[inline]
    pub fn sample(&self, frame: i64, ch: usize) -> f32 {
        if frame < 0 || frame as u64 >= self.frames {
            return 0.0;
        }
        let b = self.bytes_at(frame as u64, ch);
        match self.format {
            Format::U8 => de_u8(b),
            Format::I16 => de_i16(b),
            Format::I24 => de_i24(b),
            Format::I32 => de_i32(b),
            Format::F32 => de_f32(b),
            Format::F64 => de_f64(b),
        }
    }

    /// Call `f` for each sample of one channel in `range`, clipped to the file.
    pub fn for_each(&self, range: Range<u64>, ch: usize, f: impl FnMut(f32)) {
        match self.format {
            Format::U8 => self.walk(range, ch, de_u8, f),
            Format::I16 => self.walk(range, ch, de_i16, f),
            Format::I24 => self.walk(range, ch, de_i24, f),
            Format::I32 => self.walk(range, ch, de_i32, f),
            Format::F32 => self.walk(range, ch, de_f32, f),
            Format::F64 => self.walk(range, ch, de_f64, f),
        }
    }

    #[inline(always)]
    fn walk(&self, r: Range<u64>, ch: usize, de: impl Fn(&[u8]) -> f32, mut f: impl FnMut(f32)) {
        let n = self.format.bytes();
        let align = n * self.channels;
        let end = r.end.min(self.frames) as usize;
        let start = (r.start as usize).min(end);
        let bytes = &self.map[self.data.start + start * align..self.data.start + end * align];
        for frame in bytes.chunks_exact(align) {
            f(de(&frame[ch * n..ch * n + n]));
        }
    }

    /// Ask the kernel to load these frames soon, without waiting for it.
    pub fn prefetch(&self, range: Range<u64>) {
        let align = self.format.bytes() * self.channels;
        let end = range.end.min(self.frames) as usize;
        let start = (range.start as usize).min(end);
        if end > start {
            let _ = self.map.advise_range(
                Advice::WillNeed,
                self.data.start + start * align,
                (end - start) * align,
            );
        }
    }
}

#[inline(always)]
fn de_u8(b: &[u8]) -> f32 {
    (b[0] as f32 - 128.0) / 128.0
}
#[inline(always)]
fn de_i16(b: &[u8]) -> f32 {
    i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0
}
#[inline(always)]
fn de_i24(b: &[u8]) -> f32 {
    (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8388608.0
}
#[inline(always)]
fn de_i32(b: &[u8]) -> f32 {
    i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2147483648.0
}
#[inline(always)]
fn de_f32(b: &[u8]) -> f32 {
    clean(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}
#[inline(always)]
fn de_f64(b: &[u8]) -> f32 {
    clean(f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f32)
}
/// Broken float files may hold NaN or infinity; never send those to a speaker.
#[inline(always)]
fn clean(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Write;

    pub fn wav_bytes(tag: u16, bits: u16, ch: u16, rate: u32, data: &[u8]) -> Vec<u8> {
        let align = ch * bits / 8;
        let mut v = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        v.extend(16u32.to_le_bytes());
        v.extend(tag.to_le_bytes());
        v.extend(ch.to_le_bytes());
        v.extend(rate.to_le_bytes());
        v.extend((rate * align as u32).to_le_bytes());
        v.extend(align.to_le_bytes());
        v.extend(bits.to_le_bytes());
        v.extend(b"data");
        v.extend((data.len() as u32).to_le_bytes());
        v.extend(data);
        v
    }

    pub fn open_bytes(b: &[u8]) -> Result<Wav, WavError> {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(b).unwrap();
        Wav::open(f.path())
    }

    pub fn wav_i16(ch: u16, rate: u32, samples: &[i16]) -> Wav {
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        open_bytes(&wav_bytes(1, 16, ch, rate, &data)).unwrap()
    }

    #[test]
    fn reads_every_format_exactly() {
        let w = open_bytes(&wav_bytes(1, 8, 1, 8000, &[0, 128, 255])).unwrap();
        assert_eq!(w.raw(0, 0), Some(Raw::Int(-128)));
        assert_eq!(w.raw(2, 0), Some(Raw::Int(127)));
        assert_eq!(w.raw(3, 0), None);
        let w = wav_i16(2, 44100, &[1, -2, 32767, -32768]);
        assert_eq!((w.frames, w.raw(1, 1)), (2, Some(Raw::Int(-32768))));
        assert_eq!(w.sample(1, 1), -1.0);
        assert_eq!(w.bitrate(), 1_411_200);
        let w = open_bytes(&wav_bytes(1, 24, 1, 8000, &[0xff, 0xff, 0xff, 0, 0, 0x80])).unwrap();
        assert_eq!(w.raw(0, 0), Some(Raw::Int(-1)));
        assert_eq!(w.raw(1, 0), Some(Raw::Int(-8388608)));
        let w = open_bytes(&wav_bytes(1, 32, 1, 8000, &i32::MIN.to_le_bytes())).unwrap();
        assert_eq!(w.raw(0, 0), Some(Raw::Int(i32::MIN)));
        let w = open_bytes(&wav_bytes(3, 32, 1, 8000, &0.5f32.to_le_bytes())).unwrap();
        assert_eq!(w.raw(0, 0), Some(Raw::Float(0.5)));
        let w = open_bytes(&wav_bytes(3, 64, 1, 8000, &f64::NAN.to_le_bytes())).unwrap();
        assert_eq!(w.sample(0, 0), 0.0);
    }

    #[test]
    fn tolerates_streamed_and_truncated_files() {
        let mut b = wav_bytes(1, 16, 1, 8000, &[1, 0, 2, 0, 3, 0]);
        for size in [0u32, u32::MAX, 1000] {
            b[40..44].copy_from_slice(&size.to_le_bytes());
            assert_eq!(open_bytes(&b).unwrap().frames, 3, "size {size}");
        }
        assert_eq!(open_bytes(&b[..47]).unwrap().frames, 1);
    }

    #[test]
    fn rejects_what_it_cannot_read() {
        for b in [
            b"".to_vec(),
            b"ID3 something that is not a wav".to_vec(),
            b"RIFF\0\0\0\0WAVE".to_vec(),
            wav_bytes(7, 8, 1, 8000, &[0]),
        ] {
            assert!(matches!(open_bytes(&b), Err(WavError::Unsupported(_))));
        }
        // No header prefix may ever panic.
        let b = wav_bytes(1, 16, 1, 8000, &[0; 8]);
        for n in 0..b.len() {
            let _ = open_bytes(&b[..n]);
        }
    }
}
