//! Drawing. Also records what is where, so that the mouse can find it.

use crate::{
    app::{Action, App, Colors, Hit, Play, View, HELP, MIN_LANE},
    peaks,
    spectrum::{self, Axis, Key},
    wav::Format,
    Track,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    Frame,
};

const WAVES: [Color; 6] = [
    Color::Indexed(75),
    Color::Indexed(114),
    Color::Indexed(179),
    Color::Indexed(176),
    Color::Indexed(80),
    Color::Indexed(209),
];
const DIM: Color = Color::Indexed(244);
const FAINT: Color = Color::Indexed(238);
const TEXT: Color = Color::Indexed(252);
const SELECTED: Color = Color::Indexed(24);
const CURSOR: Color = Color::Indexed(228);
const PLAYHEAD: Color = Color::Indexed(203);
const BUTTON: Color = Color::Indexed(236);

/// Distance between the brightest colour and black in spectrograms.
pub const RANGE_DB: f32 = 90.0;
/// Heat: black, blue, purple, red, orange, yellow, white. Always getting
/// brighter, so that louder never looks quieter.
const HEAT: [(u8, u8, u8); 7] = [
    (0, 0, 0),
    (20, 10, 95),
    (110, 20, 140),
    (210, 40, 60),
    (250, 130, 20),
    (252, 220, 70),
    (255, 255, 255),
];
const HEAT_256: [u8; 15] = [
    16, 17, 18, 54, 90, 126, 161, 196, 202, 208, 214, 220, 227, 230, 231,
];

/// Colour for a level between 0 and 1.
fn heat(t: f32, full_color: bool) -> Color {
    let t = t.clamp(0.0, 1.0);
    if !full_color {
        return Color::Indexed(HEAT_256[(t * (HEAT_256.len() - 1) as f32).round() as usize]);
    }
    let x = t * (HEAT.len() - 1) as f32;
    let i = (x as usize).min(HEAT.len() - 2);
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * (x - i as f32)).round() as u8;
    let (a, b) = (HEAT[i], HEAT[i + 1]);
    Color::Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// Whether the terminal can do 24-bit colour, and what to start with, from the
/// values of `YALP_COLORS` and `COLORTERM`.
pub fn color_support(wish: &str, colorterm: &str) -> (bool, Colors) {
    let known = matches!(colorterm, "truecolor" | "24bit");
    match wish {
        "24bit" => (true, Colors::Full),
        "256" => (known, Colors::Few),
        _ if known => (true, Colors::Auto),
        _ => (false, Colors::Few),
    }
}

/// Just wide enough for the buttons and the longest sample value.
fn gutter_width(app: &App) -> u16 {
    let value = |t: &Track| match t.wav.format {
        Format::U8 | Format::I16 | Format::I24 => 8,
        Format::F32 | Format::F64 => 9,
        Format::I32 => 11,
    };
    // Plus the focus mark and a space.
    app.tracks.iter().map(value).max().unwrap_or(0) + 2
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let buf = f.buffer_mut();
    app.hits.clear();
    let gutter = gutter_width(app);
    if area.width < gutter + 10 || area.height < 7 {
        buf.set_stringn(
            0,
            0,
            "terminal too small",
            area.width as usize,
            Style::new(),
        );
        return;
    }
    app.wave = Rect::new(gutter, 2, area.width - gutter, area.height - 4);
    if app.auto_height {
        auto_heights(app);
    }
    let last = app.lanes.len() - 1;
    app.content_rows = app.lane_row(last) + app.lanes[last].height + 1;
    app.clamp_view();

    deck(buf, app, area);
    ruler(buf, app);
    tracks(buf, app);
    scrollbar(buf, app);
    status(buf, app, Rect::new(0, area.height - 1, area.width, 1));
    if app.help {
        help(buf, area, app.help_search.as_deref());
    }
}

/// Share the screen, as long as every lane stays usable. Spectrograms need
/// more rows than waves to be readable.
fn auto_heights(app: &mut App) {
    let taken = app.tracks.len() + app.lanes.len();
    let mut room = (app.wave.height as usize).saturating_sub(taken);
    let weight = |v: View| if v == View::Wave { 1 } else { 2 };
    let audible: Vec<bool> = (0..app.lanes.len()).map(|i| app.audible(i)).collect();
    // With everything silenced there is nothing to make room for.
    let shrink = app.shrink_silent && audible.contains(&true);
    let mut weights = 0;
    for (l, audible) in app.lanes.iter().zip(&audible) {
        if shrink && !audible {
            room = room.saturating_sub(MIN_LANE as usize);
        } else {
            weights += weight(l.view);
        }
    }
    for (l, audible) in app.lanes.iter_mut().zip(audible) {
        if shrink && !audible {
            l.height = MIN_LANE;
            continue;
        }
        // A share of what is left, rounded up, leaves no rows over.
        let share = (room * weight(l.view)).div_ceil(weights);
        room -= share;
        weights -= weight(l.view);
        let min = if l.view == View::Wave {
            MIN_LANE + 1
        } else {
            8
        };
        l.height = (share as u16).max(min);
    }
}

fn put(buf: &mut Buffer, x: u16, y: u16, text: &str, style: Style) -> u16 {
    let room = buf.area.width.saturating_sub(x);
    buf.set_stringn(x, y, text, room as usize, style).0
}

fn width(s: &str) -> u16 {
    s.chars().count() as u16
}

fn deck(buf: &mut Buffer, app: &mut App, area: Rect) {
    let playing = app.play == Play::Playing;
    let play = if playing {
        " ‖ Pause "
    } else {
        " ► Play  "
    };
    let buttons = [
        (" |◄ ", Action::Restart, false),
        (play, Action::PlayPause, playing),
        (" ■ Stop ", Action::Stop, false),
        (" Repeat ", Action::Repeat, app.repeat),
        (
            if app.follow { " Follow " } else { " Locked " },
            Action::Follow,
            app.follow,
        ),
        (" Exact ", Action::Exact, app.exact_shown()),
        (" ? ", Action::Help, false),
    ];
    let mut x = 0;
    for (label, action, on) in buttons {
        let style = if on {
            Style::new().fg(Color::Black).bg(WAVES[0])
        } else {
            Style::new().fg(TEXT).bg(BUTTON)
        };
        app.hits
            .push((Rect::new(x, 0, width(label), 1), Hit::Button(action)));
        x = put(buf, x, 0, label, style) + 1;
    }
    let pos = app.playhead.unwrap_or(app.cursor as f64);
    let hours = app.len >= 3600.0 * app.rate;
    let time = format!(
        "{} / {}",
        clock(pos / app.rate, 3, hours),
        clock(app.len / app.rate, 3, hours)
    );
    let tx = area.width.saturating_sub(width(&time) + 1);
    if tx >= x {
        put(
            buf,
            tx,
            0,
            &time,
            Style::new().fg(TEXT).add_modifier(Modifier::BOLD),
        );
    }
    let clip = app.clip_until.is_some();
    let vol = if clip {
        " CLIP ".into()
    } else {
        format!("{:+.0} dB", app.volume)
    };
    let vx = tx.saturating_sub(width(&vol) + 2);
    if vx >= x {
        let style = if clip {
            Style::new().fg(Color::White).bg(Color::Red)
        } else {
            Style::new().fg(DIM)
        };
        put(buf, vx, 0, &vol, style);
        app.hits
            .push((Rect::new(vx, 0, width(&vol), 1), Hit::Volume));
    }
}

/// `1:02:03.456` with the given number of decimals.
pub fn clock(secs: f64, decimals: usize, hours: bool) -> String {
    let unit = 10u64.pow(decimals as u32);
    let t = (secs.max(0.0) * unit as f64 + 1e-6).floor() as u64;
    let (s, frac) = (t / unit, t % unit);
    let mut out = if hours || s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    };
    if decimals > 0 {
        out += &format!(".{frac:0decimals$}");
    }
    out
}

fn ruler(buf: &mut Buffer, app: &mut App) {
    let w = app.wave;
    let y = 1;
    app.hits.push((Rect::new(w.x, y, w.width, 1), Hit::Ruler));
    buf.set_style(Rect::new(0, y, buf.area.width, 1), Style::new().fg(DIM));
    // At least this many timeline frames between labels.
    let min = 16.0 * 2.0 * app.spp;
    let by_sample = app.spp < 0.5;
    let (step, decimals) = if by_sample {
        (
            [1.0, 2.0, 5.0, 10.0, 20.0, 50.0]
                .into_iter()
                .find(|s| *s >= min)
                .unwrap_or(100.0),
            0,
        )
    } else {
        nice_step(min / app.rate)
    };
    let step_frames = if by_sample { step } else { step * app.rate };
    let mut i = (app.start / step_frames).floor() as u64;
    loop {
        let t = i as f64 * step_frames;
        let dot = app.dot_of(t);
        if dot >= app.dots() as i64 || t > app.len {
            break;
        }
        if dot >= 0 {
            let label = if by_sample {
                format!("╷#{t:.0}")
            } else {
                format!("╷{}", clock(i as f64 * step, decimals, false))
            };
            put(buf, w.x + (dot / 2) as u16, y, &label, Style::new().fg(DIM));
        }
        i += 1;
    }
    if let Some((a, b)) = app.sel {
        for cx in 0..w.width {
            if selected(app, cx, a, b) {
                buf[(w.x + cx, y)].set_bg(SELECTED);
            }
        }
    }
    for (frame, color) in marks(app) {
        let dot = app.dot_of(frame);
        if (0..app.dots() as i64).contains(&dot) {
            buf[(w.x + (dot / 2) as u16, y)].set_char('▼').set_fg(color);
        }
    }
}

/// Seconds between labels, and the decimals needed to tell them apart.
fn nice_step(min: f64) -> (f64, usize) {
    for s in [
        1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1800.0,
    ] {
        if min > 0.5 && s >= min {
            return (s, 0);
        }
    }
    if min > 1800.0 {
        return ((min / 3600.0).ceil() * 3600.0, 0);
    }
    for d in (1..=6).rev() {
        for m in [1.0, 2.0, 5.0] {
            let s = m / 10f64.powi(d);
            if s >= min {
                return (s, d as usize);
            }
        }
    }
    (1.0, 0)
}

/// Later ones are drawn over earlier ones.
fn marks(app: &App) -> impl Iterator<Item = (f64, Color)> {
    [
        app.cursor_shown.then_some((app.cursor as f64, CURSOR)),
        app.playhead.map(|p| (p, PLAYHEAD)),
    ]
    .into_iter()
    .flatten()
}

fn selected(app: &App, cell: u16, a: u64, b: u64) -> bool {
    let dot = cell as i64 * 2;
    let (from, to) = (app.dot_of(a as f64), app.dot_of(b as f64));
    dot + 1 >= from && dot < to.max(from + 1)
}

fn tracks(buf: &mut Buffer, app: &mut App) {
    request_spectrum(app);
    let view = app.wave;
    let to_screen = |row: u16| {
        let y = row.checked_sub(app.vscroll)?;
        (y < view.height).then_some(view.y + y)
    };
    let mut hits = Vec::new();
    let mut reading = None;
    for i in 0..app.lanes.len() {
        let lane = &app.lanes[i];
        let top = app.lane_row(i);
        let track = &app.tracks[lane.track];
        let color = WAVES[lane.track % WAVES.len()];
        if lane.ch == 0 {
            if let Some(y) = to_screen(top - 1) {
                let style = Style::new().fg(color).add_modifier(Modifier::BOLD);
                let info = info(track);
                let room = (buf.area.width as usize).saturating_sub(info.chars().count() + 3);
                let x = buf.set_stringn(0, y, &track.name, room, style).0;
                put(buf, x + 2, y, &info, Style::new().fg(DIM));
            }
        }
        if let Some(y) = to_screen(top + lane.height) {
            let hot = app.hover == Some(i);
            let style = Style::new().fg(if hot { CURSOR } else { FAINT });
            // An x/y plot goes on beside the line between its channels.
            let w = if lane.view == View::Xy && lane.ch == 0 {
                view.x
            } else {
                buf.area.width
            };
            put(buf, 0, y, &"─".repeat(w as usize), style);
            hits.push((Rect::new(0, y, w, 1), Hit::Edge(i)));
        }
        if lane.view == View::Xy && lane.ch == 0 {
            let h = lane.height + 1 + app.lanes[i + 1].height;
            let rows: Vec<(u16, u16)> = (0..h)
                .filter_map(|r| Some((r, to_screen(top + r)?)))
                .collect();
            for &(_, y) in &rows {
                hits.push((Rect::new(view.x, y, view.width, 1), Hit::Gutter(i)));
            }
            xy_plot(buf, app, i, h, &rows);
        }
        let rows: Vec<(u16, u16)> = (0..lane.height)
            .filter_map(|r| Some((r, to_screen(top + r)?)))
            .collect();
        if rows.is_empty() {
            continue;
        }
        for &(r, y) in &rows {
            hits.push((Rect::new(0, y, view.x, 1), Hit::Gutter(i)));
            if lane.view != View::Xy {
                hits.push((Rect::new(view.x, y, view.width, 1), Hit::Wave(i)));
            }
            gutter(buf, app, i, r, y, &mut hits);
        }
        if lane.view == View::Xy {
            continue;
        }
        let color = if app.audible(i) {
            color
        } else {
            Color::Indexed(240)
        };
        // Rows for the wave, above those for the spectrogram.
        let split = match lane.view {
            View::Wave => lane.height,
            View::Both if lane.height >= 4 => (lane.height / 3).max(2),
            _ => 0,
        };
        let (upper, mut lower): (Vec<_>, Vec<_>) = rows.into_iter().partition(|(r, _)| *r < split);
        if !upper.is_empty() {
            wave(buf, app, i, color, split, &upper);
        }
        if !lower.is_empty() {
            lower.iter_mut().for_each(|(r, _)| *r -= split);
            reading = reading.or(spectrogram(buf, app, i, lane.height - split, &lower));
        }
    }
    app.hits.extend(hits);
    app.reading = reading;
}

fn gutter(buf: &mut Buffer, app: &App, i: usize, r: u16, y: u16, hits: &mut Vec<(Rect, Hit)>) {
    let lane = &app.lanes[i];
    let wav = &app.tracks[lane.track].wav;
    let focused = app.focus == i;
    if focused {
        buf[(0, y)].set_char('▌').set_fg(CURSOR);
    }
    let frame = track_frame(app, lane.track, app.cursor);
    let right = |buf: &mut Buffer, text: String, color| {
        let x = (app.wave.x - 1).saturating_sub(width(&text));
        put(buf, x, y, &text, Style::new().fg(color));
    };
    let raw = wav
        .raw(frame, lane.ch)
        .filter(|_| app.cursor_shown)
        .map(|r| r.to_string());
    match r {
        0 => {
            let name = match (wav.channels, lane.ch) {
                (1, _) => "mono".to_string(),
                (2, 0) => "L".to_string(),
                (2, _) => "R".to_string(),
                (_, c) => (c + 1).to_string(),
            };
            let style = Style::new().fg(if focused { Color::White } else { TEXT });
            put(buf, 1, y, &name, style);
            if lane.height >= 3 {
                let label = match lane.view {
                    View::Wave => " ~ ",
                    View::Spectrum => " ▒ ",
                    View::Both => " ~▒",
                    View::Xy => "x/y",
                };
                put(buf, 5, y, label, Style::new().fg(TEXT).bg(BUTTON));
                hits.push((Rect::new(5, y, 3, 1), Hit::View(i)));
            }
            // No row of its own for the value: squeeze it in here, if it fits.
            if let (true, Some(raw)) = (lane.height < 3, raw) {
                if width(&name) + width(&raw) + 3 <= app.wave.x {
                    right(buf, raw, CURSOR);
                }
            }
        }
        1 => {
            for (x, label, on, bg, hit) in [
                (1, " M ", lane.mute, Color::Indexed(167), Hit::Mute(i)),
                (5, " S ", lane.solo, Color::Indexed(220), Hit::Solo(i)),
            ] {
                let style = if on {
                    Style::new().fg(Color::Black).bg(bg)
                } else {
                    Style::new().fg(TEXT).bg(BUTTON)
                };
                put(buf, x, y, label, style);
                hits.push((Rect::new(x, y, 3, 1), hit));
            }
        }
        2 => {
            if let Some(raw) = raw {
                right(buf, raw, CURSOR);
            }
        }
        3 if raw.is_some() => {
            let v = wav.sample(frame as i64, lane.ch).abs();
            let db = if v > 0.0 {
                format!("{:.1}dB", 20.0 * v.log10())
            } else {
                "-∞dB".into()
            };
            right(buf, db, DIM);
        }
        _ => {}
    }
}

/// The track's own frame at a position on the timeline.
fn track_frame(app: &App, track: usize, frame: u64) -> u64 {
    let rate = app.tracks[track].wav.rate as f64;
    if rate == app.rate {
        frame
    } else {
        (frame as f64 * rate / app.rate).round() as u64
    }
}

/// Dots of a braille cell by row, for its left and right column.
const DOT: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];

struct Canvas {
    w: usize,
    h: usize,
    cells: Vec<u8>,
}

impl Canvas {
    fn vline(&mut self, x: usize, from: usize, to: usize) {
        if x < self.w * 2 {
            for y in from..=to.min(self.h * 4 - 1) {
                self.cells[y / 4 * self.w + x / 2] |= DOT[x % 2][y % 4];
            }
        }
    }
}

fn wave(buf: &mut Buffer, app: &App, i: usize, color: Color, height: u16, rows: &[(u16, u16)]) {
    let view = app.wave;
    let lane = &app.lanes[i];
    let track = &app.tracks[lane.track];
    let wav = &track.wav;
    let (w, h) = (view.width as usize, height as usize);
    let mut canvas = Canvas {
        w,
        h,
        cells: vec![0; w * h],
    };
    let y_of = |v: f32| ((1.0 - v.clamp(-1.0, 1.0)) * 0.5 * (h * 4 - 1) as f32).round() as usize;
    let first = app.first_dot();
    let ratio = wav.rate as f64 / app.rate;
    let per_dot = app.spp * ratio;
    // (column, row, text) drawn over the wave
    let mut labels: Vec<(i64, usize, String, Color)> = Vec::new();

    if per_dot >= 1.0 {
        let frame = |dot: i64| (dot as f64 * per_dot + 1e-6).floor() as u64;
        let direct = per_dot < peaks::BASE as f64;
        let origin = frame(first);
        let mut samples = Vec::new();
        if direct {
            wav.for_each(origin..frame(first + 2 * w as i64) + 1, lane.ch, |v| {
                samples.push(v)
            });
        }
        let mut prev: Option<peaks::MinMax> = None;
        for x in 0..2 * w {
            let from = frame(first + x as i64);
            let to = frame(first + x as i64 + 1).max(from + 1);
            if from >= wav.frames {
                break;
            }
            let p = if direct {
                let to = ((to - origin) as usize).min(samples.len());
                let s = &samples[(from - origin) as usize..to];
                Some(s.iter().fold(peaks::EMPTY, |a, &v| peaks::join(a, (v, v))))
            } else {
                track.peaks.query(lane.ch, from, to)
            };
            if let Some((lo, hi)) = p {
                // Reach over to the previous column so the line never breaks.
                let (plo, phi) = prev.unwrap_or((lo, hi));
                canvas.vline(x, y_of(hi.max(plo)), y_of(lo.min(phi)));
            }
            prev = p;
        }
    } else {
        let x_of = |n: u64| app.dot_of(n as f64 / ratio);
        let gap = 1.0 / per_dot;
        let n0 = ((first as f64 * per_dot).floor() as u64).saturating_sub(1);
        let n1 = (((first + 2 * w as i64) as f64 * per_dot).ceil() as u64 + 1).min(wav.frames);
        for n in n0..n1 {
            let (x, v) = (x_of(n), wav.sample(n as i64, lane.ch));
            let y = y_of(v);
            if n + 1 < n1 {
                let (x2, v2) = (x_of(n + 1), wav.sample(n as i64 + 1, lane.ch));
                let mut last = y;
                for xi in x..=x2 {
                    let t = (xi - x) as f32 / (x2 - x).max(1) as f32;
                    let yi = y_of(v + (v2 - v) * t);
                    if xi >= 0 {
                        canvas.vline(xi as usize, last.min(yi), last.max(yi));
                    }
                    last = yi;
                }
            }
            if gap >= 4.0 {
                labels.push((x.div_euclid(2), y / 4, "●".into(), color));
                let text = wav
                    .raw(n, lane.ch)
                    .map(|r| r.to_string())
                    .unwrap_or_default();
                if gap / 2.0 > width(&text) as f64 + 1.0 && h > 2 {
                    // Beside the line rather than on it, where there is room.
                    let row = if (v >= 0.0 && y / 4 > 0) || y / 4 + 1 >= h {
                        y / 4 - 1
                    } else {
                        y / 4 + 1
                    };
                    let (cx, tw) = (x.div_euclid(2), width(&text) as i64);
                    // Keep the value of a visible sample whole at the edges.
                    let mut at = cx - tw / 2;
                    if (0..w as i64).contains(&cx) {
                        at = at.min(w as i64 - tw).max(0);
                    }
                    labels.push((at, row, text, TEXT));
                }
            }
        }
    }

    let mut lines: Vec<(usize, Color)> = Vec::new();
    for (frame, c) in marks(app) {
        let dot = app.dot_of(frame);
        if (0..2 * w as i64).contains(&dot) {
            canvas.vline(dot as usize, 0, h * 4 - 1);
            lines.push((dot as usize / 2, c));
        }
    }
    for &(r, y) in rows {
        for cx in 0..w {
            let cell = &mut buf[(view.x + cx as u16, y)];
            let bits = canvas.cells[r as usize * w + cx];
            if bits != 0 {
                cell.set_char(char::from_u32(0x2800 + bits as u32).unwrap())
                    .set_fg(color);
            }
            if app.sel.is_some_and(|(a, b)| selected(app, cx as u16, a, b)) {
                cell.set_bg(SELECTED);
            }
        }
        for (x, row, text, c) in &labels {
            if *row == r as usize {
                for (k, ch) in text.chars().enumerate() {
                    let cx = x + k as i64;
                    if (0..w as i64).contains(&cx) {
                        buf[(view.x + cx as u16, y)].set_char(ch).set_fg(*c);
                    }
                }
            }
        }
        for &(cx, c) in &lines {
            buf[(view.x + cx as u16, y)].set_fg(c);
        }
    }
}

/// The left channel against the right, as on an oscilloscope: samples are
/// joined by lines, and brighter where the beam spends more time.
fn xy_plot(buf: &mut Buffer, app: &App, i: usize, height: u16, rows: &[(u16, u16)]) {
    let view = app.wave;
    let lane = &app.lanes[i];
    let wav = &app.tracks[lane.track].wav;
    // A square with a cell in its centre. Cells are twice as high as wide.
    let h = (height.min(view.width.div_ceil(2)) as usize - 1) | 1;
    let h = if h > height as usize { h - 2 } else { h };
    let w = 2 * h - 1;
    let size = (2 * w - 1) as f32;
    let (left, top) = ((view.width as usize - w) / 2, (height as usize - h) / 2);
    let mut canvas = Canvas {
        w,
        h,
        cells: vec![0; w * h],
    };
    let mut energy = vec![0f32; w * h];

    let ratio = wav.rate as f64 / app.rate;
    let (a, b) = app.xy_range();
    let from = (a.max(0.0) * ratio).round() as u64;
    let to = ((b.max(0.0) * ratio).round() as u64).min(wav.frames);
    let gain = 10f32.powf(app.xy_gain / 20.0);
    let dot = |n: u64| {
        let (l, r) = (wav.sample(n as i64, 0), wav.sample(n as i64, 1));
        let (x, y) = if app.xy_turned {
            ((r - l) / 2.0, (l + r) / 2.0)
        } else {
            (l, r)
        };
        let at = |v: f32| ((v * gain).clamp(-1.0, 1.0) + 1.0) * 0.5 * size;
        // The plot is a little higher than wide: keep it in the middle.
        (at(x), at(-y) + (h * 4 - 2 * w) as f32 / 2.0)
    };
    // Of a long selection, pieces spread evenly have to do.
    const PIECE: u64 = 1000;
    const PIECES: u64 = 200;
    let len = to.saturating_sub(from);
    let (step, piece) = if len > PIECE * PIECES {
        (len / PIECES, PIECE)
    } else {
        (len.max(1), len)
    };
    for start in (from..to).step_by(step as usize) {
        let mut last = dot(start);
        for n in start..(start + piece).min(to) {
            let p = dot(n);
            let (dx, dy) = (p.0 - last.0, p.1 - last.1);
            let steps = dx.abs().max(dy.abs()).ceil().max(1.0);
            for s in 1..=steps as usize {
                let t = s as f32 / steps;
                let x = (last.0 + dx * t).round() as usize;
                let y = (last.1 + dy * t).round() as usize;
                canvas.vline(x, y, y);
                energy[y / 4 * w + x / 2] += 1.0 / steps;
            }
            last = p;
        }
    }

    let most = energy.iter().fold(0f32, |a, &b| a.max(b)).ln_1p();
    let full = app.draw_full_color();
    let silent = !app.audible(i) && !app.audible(i + 1);
    for &(row, y) in rows {
        let Some(r) = (row as usize).checked_sub(top).filter(|r| *r < h) else {
            continue;
        };
        for c in 0..w {
            let cell = &mut buf[(view.x + (left + c) as u16, y)];
            let bits = canvas.cells[r * w + c];
            if bits != 0 {
                let level = energy[r * w + c].ln_1p() / most;
                cell.set_char(char::from_u32(0x2800 + bits as u32).unwrap())
                    .set_fg(if silent {
                        Color::Indexed(240)
                    } else {
                        // Even the faintest trace is to be seen.
                        heat(0.35 + 0.6 * level, full)
                    });
                continue;
            }
            let axis = match (r == h / 2, c == w / 2) {
                (true, true) => '┼',
                (true, _) => '─',
                (_, true) => '│',
                _ => continue,
            };
            cell.set_char(axis).set_fg(FAINT);
        }
    }
    let secs = (b - a) / app.rate;
    let mut text = if secs < 1.0 {
        format!("{:.0} ms", secs * 1000.0)
    } else {
        format!("{secs:.1} s")
    };
    if app.xy_gain > 0.0 {
        text += &format!(" {:+.0} dB", app.xy_gain);
    }
    let right = left + w - 1;
    let labels = if app.xy_turned {
        [(left, top, "L"), (right, top, "R")]
    } else {
        [(right, top + h / 2, "L"), (left + w / 2, top, "R")]
    };
    for &(row, y) in rows {
        for (x, r, name) in labels {
            if r == row as usize {
                put(buf, view.x + x as u16, y, name, Style::new().fg(TEXT));
            }
        }
        // In a corner that the trace rarely gets to.
        if row == if app.xy_turned { height - 1 } else { 0 } {
            put(buf, view.x, y, &text, Style::new().fg(DIM));
        }
    }
}

/// First spectrogram column on screen. They are two dots wide, like a cell.
fn first_column(app: &App) -> i64 {
    app.first_dot().div_euclid(2)
}

fn request_spectrum(app: &mut App) {
    let (top, bottom) = (app.vscroll, app.vscroll + app.wave.height);
    let lanes: Vec<(usize, usize)> = (0..app.lanes.len())
        .filter(|&i| {
            let row = app.lane_row(i);
            app.lanes[i].view.has_spectrum() && row < bottom && row + app.lanes[i].height > top
        })
        .map(|i| (app.lanes[i].track, app.lanes[i].ch))
        .collect();
    if lanes.is_empty() {
        return;
    }
    let (first, w) = (first_column(app), app.wave.width as i64);
    // While playing, also what is about to scroll into view.
    let ahead = if app.play == Play::Playing && app.follow {
        w / 6
    } else {
        0
    };
    let width = app.spp * 2.0;
    let last = ((app.len / width).ceil() as i64).min(first + w + ahead);
    let wanted: Vec<Key> = (first..last)
        .flat_map(|k| lanes.iter().map(move |&(track, ch)| Key { track, ch, k }))
        .collect();
    app.spectrum.request(width, &wanted);
}

/// Two pixels per cell: the upper half block in the foreground colour over the
/// background colour. Returns what is under the mouse.
fn spectrogram(
    buf: &mut Buffer,
    app: &App,
    i: usize,
    h: u16,
    rows: &[(u16, u16)],
) -> Option<String> {
    let view = app.wave;
    let lane = &app.lanes[i];
    let wav = &app.tracks[lane.track].wav;
    let axis = Axis {
        log: app.log_axis,
        nyquist: wav.rate as f64 / 2.0,
        pixels: h as usize * 2,
    };
    let first = first_column(app);
    let columns = app
        .spectrum
        .columns(lane.track, lane.ch, first..first + view.width as i64);
    let end = wav.frames as f64 * app.rate / wav.rate as f64 / (app.spp * 2.0);
    let full = app.draw_full_color();
    let quiet = !app.audible(i);
    let mut bands = Vec::new();
    let mut bins = 0;
    let mut reading = None;
    for (cx, column) in columns.iter().enumerate() {
        let Some(column) = column else { continue };
        if (first + cx as i64) as f64 >= end {
            break;
        }
        if bins != column.len() {
            bins = column.len();
            bands = axis.bands(bins);
        }
        // No colour is free to mark a selection or a muted channel: dim instead.
        let outside = app
            .sel
            .is_some_and(|(a, b)| !selected(app, cx as u16, a, b));
        let dim = 0.5f32.powi(outside as i32 + quiet as i32);
        for &(r, y) in rows {
            let x = view.x + cx as u16;
            let p = (h - 1 - r) as usize * 2;
            let db = [p, p + 1].map(|p| spectrum::decibel(spectrum::level(column, bands[p])));
            let [low, high] =
                db.map(|d| heat((d - app.brightest + RANGE_DB) / RANGE_DB * dim, full));
            buf[(x, y)].set_char('▀').set_fg(high).set_bg(low);
            if (app.mouse.x, app.mouse.y) == (x, y) {
                let f = axis.freq(p as f64 + 1.0);
                reading = Some(format!("{} {:.0} dB", hertz(f), db[0].max(db[1])));
            }
        }
    }
    for (frame, c) in marks(app) {
        let dot = app.dot_of(frame);
        if (0..app.dots() as i64).contains(&dot) {
            for &(_, y) in rows {
                // On black, as the palette contains the colours of these lines.
                buf[(view.x + (dot / 2) as u16, y)]
                    .set_char('│')
                    .set_fg(c)
                    .set_bg(Color::Indexed(16));
            }
        }
    }
    let mut used: Vec<i64> = Vec::new();
    for f in axis.labels() {
        let row = h as i64 - 1 - (axis.height(f) / 2.0).floor() as i64;
        // Leave a row between labels.
        if used.iter().any(|u| (u - row).abs() < 2) {
            continue;
        }
        if let Some(&(_, y)) = rows.iter().find(|(r, _)| *r as i64 == row) {
            used.push(row);
            let text = if f >= 1000.0 {
                format!("{}k", f / 1000.0)
            } else {
                f.to_string()
            };
            let style = Style::new().fg(TEXT).bg(Color::Indexed(16));
            put(buf, view.x, y, &text, style);
        }
    }
    reading
}

fn hertz(f: f64) -> String {
    if f >= 1000.0 {
        format!("{:.2} kHz", f / 1000.0)
    } else {
        format!("{f:.0} Hz")
    }
}

fn scrollbar(buf: &mut Buffer, app: &mut App) {
    let w = app.wave;
    let y = w.y + w.height;
    app.hits
        .push((Rect::new(w.x, y, w.width, 1), Hit::Scrollbar));
    let cell = |f: f64| (f / app.len * w.width as f64) as u16;
    let from = cell(app.start).min(w.width - 1);
    let to = cell(app.start + app.span()).clamp(from + 1, w.width);
    for cx in 0..w.width {
        let on = (from..to).contains(&cx);
        buf[(w.x + cx, y)]
            .set_char(if on { '━' } else { '─' })
            .set_fg(if on { DIM } else { FAINT });
    }
    for (f, c) in marks(app) {
        buf[(w.x + cell(f).min(w.width - 1), y)]
            .set_char('┃')
            .set_fg(c);
    }
    let secs = app.span().min(app.len) / app.rate;
    let text = match secs {
        s if s < 0.1 => format!("{:.2} ms", s * 1e3),
        s if s < 60.0 => format!("{s:.2} s"),
        s => clock(s, 0, false),
    };
    put(buf, 1, y, &text, Style::new().fg(DIM));
}

fn status(buf: &mut Buffer, app: &App, area: Rect) {
    let y = area.y;
    buf.set_style(area, Style::new().fg(TEXT).bg(BUTTON));
    if let Some(p) = &app.prompt {
        let x = put(buf, 1, y, &format!("go to: {p}"), Style::new());
        put(buf, x, y, "█", Style::new());
        return;
    }
    let info = info(&app.tracks[app.lanes[app.focus].track]);
    let ix = area.width.saturating_sub(width(&info) + 1);
    let t = |f: u64| clock(f as f64 / app.rate, 4, false);
    let left = if let Some(m) = app.message() {
        m.to_string()
    } else {
        let mut s = if app.cursor_shown {
            format!("{} #{}", t(app.cursor), app.cursor)
        } else {
            "no cursor".to_string()
        };
        if let Some((a, b)) = app.sel {
            s += &format!(
                "  sel {} – {} = {:.4} s",
                t(a),
                t(b),
                (b - a) as f64 / app.rate
            );
        }
        if let Some(r) = &app.reading {
            s += &format!("  ┊ {r}");
        }
        if app.visual {
            s += "  SELECT";
        }
        let (done, all) = app.tracks.iter().fold((0, 0), |(d, a), t| {
            let p = t.peaks.progress();
            (d + p.0, a + p.1)
        });
        if done < all {
            s += &format!("  reading {}%", done * 100 / all);
        }
        s
    };
    let end = put(buf, 1, y, &left, Style::new());
    // The track titles show this as well, but they can scroll away.
    if end + 2 <= ix {
        put(buf, ix, y, &info, Style::new().fg(DIM));
    }
}

/// Sample rate, bit rate and so on; of the original if it was converted.
pub fn info(t: &Track) -> String {
    let w = &t.wav;
    let channels = match w.channels {
        1 => "mono".to_string(),
        2 => "stereo".to_string(),
        n => format!("{n} ch"),
    };
    let khz = format!("{} kHz", w.rate as f64 / 1000.0);
    let kbps = |b: u64| format!("{} kb/s", (b as f64 / 1000.0).round());
    match &t.origin {
        None => format!(
            "{khz} · {} · {channels} · {}",
            w.format.label(),
            kbps(w.bitrate())
        ),
        Some(o) => {
            let codec = o.codec.as_deref().unwrap_or("unknown codec");
            let rate = o.bitrate.map_or("? kb/s".into(), kbps);
            let about = if o.estimated { "~" } else { "" };
            format!(
                "{khz} · {codec} · {channels} · {about}{rate} · via {}",
                o.tool
            )
        }
    }
}

/// Where `needle` occurs in `text`, in characters, ignoring case.
fn find(text: &str, needle: &str) -> Vec<usize> {
    let lower = |s: &str| -> Vec<char> {
        let one = |c: char| c.to_lowercase().next().unwrap_or(c);
        s.chars().map(one).collect()
    };
    let (text, needle) = (lower(text), lower(needle));
    if needle.is_empty() {
        return Vec::new();
    }
    let hits = text.windows(needle.len()).enumerate();
    hits.filter(|(_, w)| *w == needle).map(|(i, _)| i).collect()
}

fn help(buf: &mut Buffer, area: Rect, search: Option<&str>) {
    const COLUMN: u16 = 60;
    let rows = area.height.saturating_sub(2).max(1) as usize;
    let fits = HELP.len() <= rows;
    // Without room for everything, drop the blank lines and use two columns.
    let lines: Vec<_> = HELP
        .iter()
        .filter(|l| fits || !(l.0.is_empty() && l.1.is_empty()))
        .collect();
    let columns = if fits {
        1
    } else {
        lines
            .len()
            .div_ceil(rows)
            .min((area.width / 40).max(1) as usize)
    };
    let per = lines.len().div_ceil(columns).min(rows);
    let cw = COLUMN.min((area.width - 2) / columns as u16);
    let (w, h) = (cw * columns as u16 + 2, per as u16 + 2);
    let r = Rect::new((area.width - w) / 2, (area.height - h) / 2, w, h);
    let bg = Style::new().fg(TEXT).bg(Color::Indexed(235));
    for y in r.y..r.y + r.height {
        for x in r.x..r.x + r.width {
            buf[(x, y)].reset();
            buf[(x, y)].set_style(bg);
        }
    }
    let needle = search.unwrap_or("");
    let found = |l: &(&str, &str)| !find(l.0, needle).is_empty() || !find(l.1, needle).is_empty();
    let hits = lines.iter().filter(|l| found(l)).count();
    let hint = match search {
        None => "/ search   any other key closes".to_string(),
        Some("") => "/█".to_string(),
        Some(s) => format!("/{s}█  {hits} found"),
    };
    let room = (w - 2) as usize;
    buf.set_stringn(r.x + 2, r.y + h - 1, hint, room, bg.fg(DIM));
    // If not everything fits, make sure that what was found does.
    let cut = lines.len() > per * columns && hits > 0;
    let shown = lines.into_iter().filter(|l| !cut || found(l));
    for (i, line) in shown.enumerate() {
        let (key, what) = line;
        let (c, row) = (i / per, i % per);
        if c >= columns {
            break;
        }
        let (x, y) = (r.x + 1 + c as u16 * cw, r.y + 1 + row as u16);
        let dim = !needle.is_empty() && !found(line);
        let fg = |c| bg.fg(if dim { DIM } else { c });
        for (x, text, room, style) in [
            (x + 1, key, 15, fg(CURSOR)),
            (x + 17, what, cw - 17, fg(TEXT)),
        ] {
            buf.set_stringn(x, y, text, room as usize, style);
            for at in find(text, needle) {
                for cx in at..(at + needle.chars().count()).min(room as usize) {
                    buf[(x + cx as u16, y)].set_style(Style::new().fg(Color::Black).bg(CURSOR));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_support_from_environment() {
        assert_eq!(color_support("", "truecolor"), (true, Colors::Auto));
        assert_eq!(color_support("", "yes"), (false, Colors::Few));
        assert_eq!(color_support("256", "24bit"), (true, Colors::Few));
        assert_eq!(color_support("24bit", ""), (true, Colors::Full));
    }

    /// Brighter must always mean louder, with either number of colours.
    #[test]
    fn heat_gets_steadily_brighter() {
        let luma = |c| {
            let (r, g, b) = match c {
                Color::Rgb(r, g, b) => (r, g, b),
                Color::Indexed(i) => {
                    let step = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
                    let i = i - 16;
                    (step(i / 36), step(i / 6 % 6), step(i % 6))
                }
                _ => unreachable!(),
            };
            0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32
        };
        for full in [false, true] {
            let l: Vec<f32> = (0..=100)
                .map(|t| luma(heat(t as f32 / 100.0, full)))
                .collect();
            assert!(l.windows(2).all(|w| w[0] <= w[1]), "{full} {l:?}");
            assert!(l[0] == 0.0 && l[100] > 254.0);
        }
    }
}
