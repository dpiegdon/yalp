//! Application state and everything the user can do to it. Knows nothing about drawing.

use crate::{audio::Engine, spectrum::Spectrum, Track};
use ratatui::{
    crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    layout::{Position, Rect},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// Dots per sample at the closest zoom; two dots make a terminal cell.
pub const MAX_DOTS_PER_SAMPLE: f64 = 32.0;
/// With this much time or less on screen, follow mode scrolls the wave past a
/// fixed playhead. Further out it turns pages instead.
const CENTER_SECS: f64 = 10.0;
pub const MIN_LANE: u16 = 2;
/// How many milliseconds an x/y plot can show, and does at first.
const XY_MS: [u32; 11] = [1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 2000];
const XY_START: usize = 5;
/// Two clicks within this time are a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const MESSAGE: Duration = Duration::from_secs(4);
/// A selection made with keys counts as finished after this long without change.
const SETTLE: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    PlayPause,
    PlayFromCursor,
    Stop,
    Repeat,
    Follow,
    Exact,
    /// Play again from the start of what is playing, else go to the start.
    Restart,
    ToStart,
    ToEnd,
    /// Move the cursor by cells; `true` extends the selection.
    Cells(i32, bool),
    /// Move the cursor by tenths of the view.
    Tenths(i32, bool),
    /// Move the cursor by single samples.
    Samplewise(i32, bool),
    /// Move the playhead, or the cursor if not playing, by tenths of the view.
    Skip(i32),
    CursorToPlayhead,
    Visual,
    SwapEnds,
    SelectAll,
    Escape,
    Goto,
    Zoom(f64),
    ZoomFit,
    ZoomSelection,
    /// Scroll time by tenths of the view.
    ScrollTime(i32),
    ScrollLanes(i32),
    Focus(i32),
    Mute,
    Solo,
    /// Mute all channels of the focused file, or unmute if all are muted.
    MuteFile,
    /// The same for solo.
    SoloFile,
    ClearMuteSolo,
    Height(i32),
    HeightAll(i32),
    HeightAuto,
    /// Automatic, but with channels that cannot be heard as small as possible.
    HeightActive,
    Volume(f32),
    /// Next view for the focused lane, or for all of its file.
    View,
    ViewFile,
    Axis,
    /// Show less or more time in x/y plots, or with 0 as much as at first.
    XyTime(i32),
    /// Brightness of spectrograms, in dB.
    Bright(f32),
    /// 256 or 24-bit colours in spectrograms.
    Colors,
    Help,
    Quit,
    /// What Ctrl+Z and Ctrl+\ do in a terminal that is not in raw mode.
    Suspend,
    Abort,
}

pub const HELP: &[(&str, &str)] = &[
    ("Space", "play / pause (selection if any)"),
    ("Enter", "play from cursor / selection start"),
    ("x", "stop"),
    ("r", "repeat on/off"),
    ("R", "restart from the beginning"),
    (", .", "skip back / ahead, 1/10 of the view"),
    ("( )", "volume"),
    ("f", "follow playhead / locked view"),
    ("", ""),
    ("h l  ← →", "move cursor"),
    ("b w", "move cursor, big steps"),
    ("Alt+h l", "move cursor by one sample"),
    ("0 ^ $ Home End", "cursor to start / end"),
    ("g", "go to time (1:23.456) or sample (#1234)"),
    ("c", "put cursor at playhead"),
    ("", ""),
    ("v", "select: moving the cursor extends"),
    ("Shift+move", "extend selection (H L B W)"),
    ("o", "move other end of selection"),
    ("a", "select all"),
    ("Esc", "clear selection, then cursor"),
    ("", ""),
    ("j k  ↓ ↑", "focus channel"),
    ("m s", "mute / solo channel"),
    ("M S", "mute / solo all channels of the file"),
    ("u", "clear all mutes and solos"),
    ("Alt+j k  [ ]", "channel height"),
    ("Alt+J K  { }", "height of all channels"),
    ("=", "automatic channel heights"),
    ("Alt+=", "same, but silenced channels small"),
    ("", ""),
    ("t T", "wave / spectrogram / both / x/y: channel / file"),
    ("y", "frequency axis: logarithmic / linear"),
    ("", "x/y: turn by 45°, mono is upright"),
    ("Alt+, . /", "x/y: show less / more / default time"),
    ("< >", "spectrogram darker / brighter, x/y smaller / larger"),
    ("C", "24-bit colours: unless rolling / always / never"),
    ("", ""),
    ("+ -", "zoom in / out"),
    ("z Z", "zoom to everything / to selection"),
    ("e", "exact samples on/off"),
    ("PgUp PgDn", "scroll time (fine: Ctrl+← →)"),
    ("Ctrl+y Ctrl+e", "scroll channels"),
    ("q", "quit"),
    (
        "Ctrl+z Ctrl+\\",
        "suspend (bg plays on, fg returns) / abort",
    ),
    ("", ""),
    ("Mouse", "wheel: channels   Shift/Alt+wheel: time"),
    ("", "Ctrl+wheel: zoom   drag: select"),
    ("", "double click: play from here"),
    ("", "right click: extend selection to here"),
    ("", "ruler click: play from here"),
    ("", "drag line below a channel: height"),
];

pub fn key_action(k: &KeyEvent) -> Option<Action> {
    use Action::*;
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    let shift = k.modifiers.contains(KeyModifiers::SHIFT);
    Some(match k.code {
        KeyCode::Char('c' | 'q') if ctrl => Quit,
        KeyCode::Char('z') if ctrl => Suspend,
        // Terminals send the same code for Ctrl+\ and Ctrl+4.
        KeyCode::Char('\\' | '4') if ctrl => Abort,
        KeyCode::Char('e') if ctrl => ScrollLanes(1),
        KeyCode::Char('y') if ctrl => ScrollLanes(-1),
        KeyCode::Char(_) if ctrl => return None,
        // Down is larger, as when dragging the lower edge.
        KeyCode::Char('j') if alt => Height(1),
        KeyCode::Char('k') if alt => Height(-1),
        KeyCode::Char('J') if alt => HeightAll(1),
        KeyCode::Char('K') if alt => HeightAll(-1),
        KeyCode::Down if alt && shift => HeightAll(1),
        KeyCode::Up if alt && shift => HeightAll(-1),
        KeyCode::Down if alt => Height(1),
        KeyCode::Up if alt => Height(-1),
        KeyCode::Char('=') if alt => HeightActive,
        KeyCode::Char(',') if alt => XyTime(-1),
        KeyCode::Char('.') if alt => XyTime(1),
        KeyCode::Char('/') if alt => XyTime(0),
        KeyCode::Char('h') if alt => Samplewise(-1, false),
        KeyCode::Char('l') if alt => Samplewise(1, false),
        KeyCode::Char('H') if alt => Samplewise(-1, true),
        KeyCode::Char('L') if alt => Samplewise(1, true),
        KeyCode::Left if ctrl => ScrollTime(-1),
        KeyCode::Right if ctrl => ScrollTime(1),
        KeyCode::Left if alt => Samplewise(-1, shift),
        KeyCode::Right if alt => Samplewise(1, shift),
        KeyCode::Char(' ') => PlayPause,
        KeyCode::Enter => PlayFromCursor,
        KeyCode::Char('x') => Stop,
        KeyCode::Char('r') => Repeat,
        KeyCode::Char('R') => Restart,
        KeyCode::Char('f') => Follow,
        KeyCode::Char('e') => Exact,
        KeyCode::Char('0' | '^') | KeyCode::Home => ToStart,
        KeyCode::Char('$') | KeyCode::End => ToEnd,
        KeyCode::Char('h') => Cells(-1, false),
        KeyCode::Char('l') => Cells(1, false),
        KeyCode::Char('H') => Cells(-1, true),
        KeyCode::Char('L') => Cells(1, true),
        KeyCode::Left => Cells(-1, shift),
        KeyCode::Right => Cells(1, shift),
        KeyCode::Char('b') => Tenths(-1, false),
        KeyCode::Char('w') => Tenths(1, false),
        KeyCode::Char('B') => Tenths(-1, true),
        KeyCode::Char('W') => Tenths(1, true),
        KeyCode::Char(',') => Skip(-1),
        KeyCode::Char('.') => Skip(1),
        KeyCode::Char('c') => CursorToPlayhead,
        KeyCode::Char('v') => Visual,
        KeyCode::Char('o') => SwapEnds,
        KeyCode::Char('a') => SelectAll,
        KeyCode::Esc => Escape,
        KeyCode::Char('g') => Goto,
        KeyCode::Char('+') => Zoom(0.5),
        KeyCode::Char('-') => Zoom(2.0),
        KeyCode::Char('z') => ZoomFit,
        KeyCode::Char('Z') => ZoomSelection,
        KeyCode::PageUp => ScrollTime(-9),
        KeyCode::PageDown => ScrollTime(9),
        KeyCode::Char('j') | KeyCode::Down => Focus(1),
        KeyCode::Char('k') | KeyCode::Up => Focus(-1),
        KeyCode::Char('m') => Mute,
        KeyCode::Char('s') => Solo,
        KeyCode::Char('M') => MuteFile,
        KeyCode::Char('S') => SoloFile,
        KeyCode::Char('u') => ClearMuteSolo,
        KeyCode::Char('[') => Height(-1),
        KeyCode::Char(']') => Height(1),
        KeyCode::Char('{') => HeightAll(-1),
        KeyCode::Char('}') => HeightAll(1),
        KeyCode::Char('=') => HeightAuto,
        KeyCode::Char('(') => Volume(-1.0),
        KeyCode::Char(')') => Volume(1.0),
        KeyCode::Char('t') => View,
        KeyCode::Char('T') => ViewFile,
        KeyCode::Char('y') => Axis,
        KeyCode::Char('C') => Colors,
        KeyCode::Char('<') => Bright(-5.0),
        KeyCode::Char('>') => Bright(5.0),
        KeyCode::Char('?') | KeyCode::F(1) => Help,
        KeyCode::Char('q') => Quit,
        _ => return None,
    })
}

/// What a place on the screen does when clicked; recorded while drawing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hit {
    Button(Action),
    Volume,
    Ruler,
    Mute(usize),
    Solo(usize),
    View(usize),
    Gutter(usize),
    Wave(usize),
    Edge(usize),
    Scrollbar,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Drag {
    Select,
    Edge { lane: usize, y: u16, height: u16 },
    Scrollbar,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Play {
    Stopped,
    Playing,
    Paused(f64),
}

/// Colours of the spectrograms.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Colors {
    /// 24-bit, but 256 while the view rolls: then nearly every cell changes in
    /// every frame, which is a lot of work for the terminal.
    Auto,
    /// Always 24-bit.
    Full,
    /// Always 256.
    Few,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum View {
    Wave,
    Spectrum,
    Both,
    /// Left against right, over the space of both channels.
    Xy,
}

impl View {
    pub fn has_spectrum(self) -> bool {
        matches!(self, View::Spectrum | View::Both)
    }
}

pub struct Lane {
    pub track: usize,
    pub ch: usize,
    pub mute: bool,
    pub solo: bool,
    pub view: View,
    pub height: u16,
}

pub struct App {
    pub tracks: Arc<Vec<Track>>,
    engine: Engine,
    /// Timeline frames per second, and length in timeline frames.
    pub rate: f64,
    pub len: f64,
    pub lanes: Vec<Lane>,
    pub focus: usize,
    pub auto_height: bool,
    pub shrink_silent: bool,

    /// First visible timeline frame, and timeline frames per dot.
    pub start: f64,
    pub spp: f64,
    pub vscroll: u16,
    fit: bool,
    unzoomed: Option<(f64, f64)>,

    pub cursor: u64,
    /// Cleared with Escape. The cursor is at 0 then.
    pub cursor_shown: bool,
    anchor: u64,
    pub sel: Option<(u64, u64)>,
    pub visual: bool,

    pub play: Play,
    pub region: (f64, f64),
    region_is_sel: bool,
    /// When a selection being made with keys should start to play.
    settle_at: Option<Instant>,
    last_click: Option<(Instant, Position)>,
    pub playhead: Option<f64>,
    pub repeat: bool,
    pub follow: bool,
    pub volume: f32,

    pub spectrum: Spectrum,
    pub log_axis: bool,
    /// Level in dB that is drawn in the brightest colour.
    pub brightest: f32,
    pub colors: Colors,
    pub full_color_supported: bool,
    /// X/y plots: turned by 45 degrees, and enlarged by so many dB.
    pub xy_turned: bool,
    pub xy_gain: f32,
    /// Index into `XY_MS`.
    xy_time: usize,
    /// Frequency and level under the mouse.
    pub reading: Option<String>,

    clipped: u64,
    pub clip_until: Option<Instant>,

    /// Filled in while drawing.
    pub hits: Vec<(Rect, Hit)>,
    pub wave: Rect,
    pub content_rows: u16,
    drag: Option<Drag>,
    pub mouse: Position,
    pub hover: Option<usize>,

    pub prompt: Option<String>,
    pub help: bool,
    /// Text being searched for in the help, while searching.
    pub help_search: Option<String>,
    message: Option<(String, Instant)>,
    pub dirty: bool,
    pub quit: bool,
    /// To be raised by the main loop, once the terminal is restored.
    pub signal: Option<i32>,
}

impl App {
    /// `colors` is the value of `--colors`, or empty.
    pub fn new(tracks: Arc<Vec<Track>>, colors: &str) -> App {
        let rate = crate::timeline_rate(&tracks);
        let len = tracks
            .iter()
            .map(|t| (t.wav.frames as f64 * rate as f64 / t.wav.rate as f64).ceil())
            .fold(1.0, f64::max);
        let lanes = tracks
            .iter()
            .enumerate()
            .flat_map(|(track, t)| {
                (0..t.wav.channels).map(move |ch| Lane {
                    track,
                    ch,
                    mute: false,
                    solo: false,
                    view: View::Wave,
                    height: 4,
                })
            })
            .collect();
        let colorterm = std::env::var("COLORTERM").unwrap_or_default();
        let (full_color_supported, colors) = crate::ui::color_support(colors, &colorterm);
        App {
            engine: Engine::new(tracks.clone(), rate),
            rate: rate as f64,
            len,
            lanes,
            focus: 0,
            auto_height: true,
            shrink_silent: false,
            start: 0.0,
            spp: 1.0,
            vscroll: 0,
            fit: true,
            unzoomed: None,
            cursor: 0,
            cursor_shown: true,
            anchor: 0,
            sel: None,
            visual: false,
            play: Play::Stopped,
            region: (0.0, len),
            region_is_sel: false,
            settle_at: None,
            last_click: None,
            playhead: None,
            repeat: false,
            follow: true,
            volume: 0.0,
            spectrum: Spectrum::new(tracks.clone(), rate as f64),
            log_axis: true,
            brightest: -10.0,
            colors,
            full_color_supported,
            xy_turned: false,
            xy_gain: 0.0,
            xy_time: XY_START,
            reading: None,
            clipped: 0,
            clip_until: None,
            hits: Vec::new(),
            wave: Rect::default(),
            content_rows: 0,
            drag: None,
            mouse: Position::default(),
            hover: None,
            prompt: None,
            help: false,
            help_search: None,
            message: None,
            dirty: true,
            quit: false,
            signal: None,
            tracks,
        }
    }

    // ---- view geometry ----

    pub fn dots(&self) -> f64 {
        (self.wave.width.max(1) * 2) as f64
    }

    /// Timeline frames on screen.
    pub fn span(&self) -> f64 {
        self.spp * self.dots()
    }

    /// Index of the leftmost dot on a grid fixed to the timeline. Drawing on
    /// this grid keeps the wave from flickering while it scrolls.
    pub fn first_dot(&self) -> i64 {
        (self.start / self.spp).floor() as i64
    }

    /// Dot column of a timeline frame, relative to the view.
    pub fn dot_of(&self, frame: f64) -> i64 {
        // The nudge undoes rounding when frames and dots line up.
        (frame / self.spp + 1e-6).floor() as i64 - self.first_dot()
    }

    /// Timeline frame under a screen column, kept inside the wave area.
    fn frame_at(&self, x: u16) -> u64 {
        let w = self.wave;
        let cell = x.clamp(w.x, (w.x + w.width).saturating_sub(1).max(w.x)) - w.x;
        let f = (self.first_dot() as f64 + cell as f64 * 2.0 + 0.5) * self.spp;
        (f.round().max(0.0) as u64).min(self.len as u64)
    }

    /// Called for every frame, as the terminal may have changed size.
    pub fn clamp_view(&mut self) {
        let fit = self.len / self.dots();
        let min = 1.0 / MAX_DOTS_PER_SAMPLE;
        if self.fit || self.spp >= fit {
            self.spp = fit;
        }
        self.spp = self.spp.max(min);
        self.start = self.start.min(self.len - self.span()).max(0.0);
        self.vscroll = self
            .vscroll
            .min(self.content_rows.saturating_sub(self.wave.height));
    }

    fn zoom(&mut self, factor: f64, anchor: f64) {
        let dot = (anchor - self.start) / self.spp;
        let fit = self.len / self.dots();
        self.spp = (self.spp * factor).clamp((1.0 / MAX_DOTS_PER_SAMPLE).min(fit), fit);
        self.fit = self.spp >= fit;
        self.start = anchor - dot * self.spp;
        self.clamp_view();
    }

    fn following(&self) -> bool {
        self.follow && self.play == Play::Playing
    }

    /// What keyboard zoom should keep in place.
    fn zoom_anchor(&self) -> f64 {
        let (a, b) = (self.start, self.start + self.span());
        match self.playhead {
            Some(p) if self.following() => p,
            _ if self.cursor_shown && (a..=b).contains(&(self.cursor as f64)) => self.cursor as f64,
            _ => (a + b) / 2.0,
        }
    }

    fn scroll_time(&mut self, frames: f64) {
        if self.following() {
            self.follow = false;
            self.say("view locked, f to follow again");
        }
        self.start += frames;
        self.clamp_view();
    }

    fn scroll_lanes(&mut self, rows: i32) {
        self.vscroll = self.vscroll.saturating_add_signed(rows as i16);
        self.clamp_view();
    }

    fn show(&mut self, frame: f64) {
        if self.following() {
            return;
        }
        let span = self.span();
        if frame < self.start || frame >= self.start + span {
            self.start = frame - span / 2.0;
            self.clamp_view();
        }
    }

    /// First content row of a lane. Each track has a title row, each lane an edge row.
    pub fn lane_row(&self, lane: usize) -> u16 {
        let above: u16 = self.lanes[..lane].iter().map(|l| l.height + 1).sum();
        above + self.lanes[lane].track as u16 + 1
    }

    fn show_focus(&mut self) {
        let top = self.lane_row(self.focus);
        let bottom = top + self.lanes[self.focus].height + 1;
        let first = if self.lanes[self.focus].ch == 0 {
            top - 1
        } else {
            top
        };
        if bottom > self.vscroll + self.wave.height {
            self.vscroll = bottom - self.wave.height.min(bottom);
        }
        self.vscroll = self.vscroll.min(first);
    }

    // ---- cursor and selection ----

    fn move_cursor(&mut self, to: f64, extend: bool) {
        let to = to.clamp(0.0, self.len) as u64;
        self.cursor_shown = true;
        if extend || self.visual {
            if self.sel.is_none() {
                self.anchor = self.cursor;
            }
            self.cursor = to;
            let (a, b) = (self.anchor.min(to), self.anchor.max(to));
            self.sel = (a < b).then_some((a, b));
        } else {
            self.cursor = to;
            self.anchor = to;
            self.sel = None;
        }
        if let Play::Paused(_) = self.play {
            self.stop();
        }
    }

    /// Let a new selection take effect at once if playback is repeating, or is
    /// of a selection already. Otherwise it only matters for the next start.
    fn selection_done(&mut self) {
        self.settle_at = None;
        let (Play::Playing, Some((a, b))) = (self.play, self.sel) else {
            return;
        };
        if !(self.repeat || self.region_is_sel) {
            return;
        }
        let region = (a as f64, b as f64);
        self.region_is_sel = true;
        if self.playhead.is_some_and(|p| p >= region.0 && p < region.1) {
            self.region = region;
            self.engine.set_region(region);
        } else {
            self.play_at(region.0, region);
        }
    }

    pub fn settle(&mut self, now: Instant) {
        if self.settle_at.is_some_and(|t| now >= t) {
            self.selection_done();
        }
        // However the selection went away. But a click may be the start of a
        // new one, and a selection being made with keys can be empty.
        if self.sel.is_none() && self.drag.is_none() && !self.visual {
            self.release_region();
        }
    }

    /// Playback is no longer confined to a selection. It is not interrupted.
    fn release_region(&mut self) {
        if self.region_is_sel {
            self.region_is_sel = false;
            self.region = (0.0, self.len);
            if self.play == Play::Playing {
                self.engine.set_region(self.region);
            }
        }
    }

    /// A cleared cursor comes back where the user is looking.
    fn recall_cursor(&mut self) {
        if !self.cursor_shown {
            self.cursor_shown = true;
            self.cursor = self.start.ceil() as u64;
            self.anchor = self.cursor;
        }
    }

    fn step_cursor(&mut self, frames: f64, extend: bool) {
        self.recall_cursor();
        self.move_cursor((self.cursor as f64 + frames).round(), extend);
        self.show(self.cursor as f64);
        // Not right away, or every step would restart a tiny selection.
        self.settle_at = self.sel.map(|_| Instant::now() + SETTLE);
    }

    // ---- playback ----

    fn start_playing(&mut self) {
        let (from, region) = match self.sel {
            Some((a, b)) => (a as f64, (a as f64, b as f64)),
            None if self.cursor as f64 >= self.len => (0.0, (0.0, self.len)),
            None => (self.cursor as f64, (0.0, self.len)),
        };
        self.region_is_sel = self.sel.is_some();
        self.play_at(from, region);
    }

    fn play_at(&mut self, from: f64, region: (f64, f64)) {
        self.region = region;
        self.prefetch(from);
        self.engine.play(from, region);
        self.play = Play::Playing;
        self.playhead = Some(from);
    }

    fn stop(&mut self) {
        self.engine.stop();
        self.play = Play::Stopped;
        self.playhead = None;
    }

    /// Pause and let go of the sound device. Returns whether it was playing.
    pub fn release_audio(&mut self) -> bool {
        let playing = self.play == Play::Playing;
        if playing {
            self.act(Action::PlayPause);
        }
        self.engine.release();
        playing
    }

    /// Have the next seconds in memory before the audio callback needs them.
    fn prefetch(&self, from: f64) {
        for t in self.tracks.iter() {
            let f = (from / self.rate * t.wav.rate as f64) as u64;
            t.wav.prefetch(f..f + 3 * t.wav.rate as u64);
        }
    }

    pub fn audible(&self, lane: usize) -> bool {
        let l = &self.lanes[lane];
        !l.mute && (l.solo || !self.lanes.iter().any(|l| l.solo))
    }

    fn update_audible(&self) {
        for i in 0..self.lanes.len() {
            self.engine.set_audible(i, self.audible(i));
        }
    }

    /// Advance time: playhead, follow mode, messages, scrolling while dragging.
    pub fn tick(&mut self) {
        let now = Instant::now();
        if self.message.as_ref().is_some_and(|m| now > m.1) {
            self.message = None;
            self.dirty = true;
        }
        if self.clip_until.is_some_and(|t| now > t) {
            self.clip_until = None;
            self.dirty = true;
        }
        if let Some(e) = self.engine.take_error() {
            self.stop();
            self.say(&e);
        }
        self.settle(now);
        self.dirty |= self.spectrum.take_fresh();
        if self.play == Play::Playing {
            let (pos, ended) = self.engine.position();
            self.dirty = true;
            if ended {
                self.stop();
            } else {
                self.playhead = Some(pos);
                self.prefetch(pos);
                self.follow_playhead();
            }
            let clipped = self.engine.clipped();
            if clipped != self.clipped {
                self.clipped = clipped;
                self.clip_until = Some(now + Duration::from_secs(1));
            }
        }
        if self.drag == Some(Drag::Select) {
            let (w, x) = (self.wave, self.mouse.x);
            let by = if x < w.x || x == 0 {
                -0.02
            } else if x >= w.x + w.width.saturating_sub(1) {
                0.02
            } else {
                return;
            };
            self.start += by * self.span();
            self.clamp_view();
            self.move_cursor(self.frame_at(x) as f64, true);
            self.dirty = true;
        }
    }

    fn follow_playhead(&mut self) {
        // Do not pull the wave away from under a selection being made.
        let (Some(p), true, None) = (self.playhead, self.follow, self.drag) else {
            return;
        };
        let span = self.span();
        if span <= CENTER_SECS * self.rate {
            self.start = p - span / 2.0;
        } else if p < self.start || p >= self.start + span {
            self.start = p - span * 0.05;
        }
        self.clamp_view();
    }

    /// How long the main loop may sleep when nothing is typed.
    pub fn patience(&self) -> Duration {
        let busy = self.busy();
        let spectrum = self.lanes.iter().any(|l| l.view != View::Wave);
        if busy && spectrum {
            // Scrolling this is a lot of output. Input is still served at once.
            Duration::from_millis(33)
        } else if busy {
            Duration::from_millis(16)
        } else if spectrum && self.spectrum.pending() {
            Duration::from_millis(20)
        } else if self.tracks.iter().any(|t| !t.peaks.complete()) {
            Duration::from_millis(30)
        } else if self.message.is_some() || self.clip_until.is_some() {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(3600)
        }
    }

    /// Whether the picture is moving by itself.
    fn busy(&self) -> bool {
        self.play == Play::Playing || self.drag == Some(Drag::Select)
    }

    /// Whether the view scrolls along with the playhead, all the time.
    fn rolling(&self) -> bool {
        let span = self.span();
        self.play == Play::Playing
            && self.follow
            && span <= CENTER_SECS * self.rate
            && span < self.len
    }

    /// Whether to draw in 24-bit now.
    pub fn draw_full_color(&self) -> bool {
        match self.colors {
            Colors::Auto => !self.rolling(),
            Colors::Full => true,
            Colors::Few => false,
        }
    }

    pub fn say(&mut self, text: &str) {
        self.message = Some((text.to_string(), Instant::now() + MESSAGE));
        self.dirty = true;
    }

    pub fn message(&self) -> Option<&str> {
        self.message.as_ref().map(|m| m.0.as_str())
    }

    // ---- input ----

    pub fn key(&mut self, k: KeyEvent) {
        if k.kind == KeyEventKind::Release {
            return;
        }
        self.dirty = true;
        let action = key_action(&k);
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if let (true, Some(a @ (Action::Quit | Action::Suspend | Action::Abort))) = (ctrl, action) {
            // These work whatever else is going on.
            self.act(a);
        } else if self.help {
            self.help_key(k.code);
        } else if let Some(mut text) = self.prompt.take() {
            match k.code {
                KeyCode::Enter => match parse_time(&text, self.rate, self.cursor as f64) {
                    Some(f) => {
                        self.move_cursor(f.round(), false);
                        self.show(self.cursor as f64);
                    }
                    None => self.say("not a time: use 1:23.456, +5, -5 or #sample"),
                },
                KeyCode::Esc => {}
                KeyCode::Backspace => {
                    text.pop();
                    self.prompt = Some(text);
                }
                KeyCode::Char(c) => {
                    text.push(c);
                    self.prompt = Some(text);
                }
                _ => self.prompt = Some(text),
            }
        } else if let Some(a) = action {
            self.act(a);
        }
    }

    /// Any key closes the help, except while searching it.
    fn help_key(&mut self, code: KeyCode) {
        match (&mut self.help_search, code) {
            (None, KeyCode::Char('/')) => self.help_search = Some(String::new()),
            (None, _) => self.help = false,
            (Some(_), KeyCode::Enter | KeyCode::Esc) => self.help_search = None,
            (Some(text), KeyCode::Backspace) => {
                text.pop();
            }
            (Some(text), KeyCode::Char(c)) => text.push(c),
            _ => {}
        }
    }

    pub fn act(&mut self, a: Action) {
        self.dirty = true;
        match a {
            Action::PlayPause => match self.play {
                Play::Stopped => self.start_playing(),
                Play::Paused(p) => self.play_at(p, self.region),
                Play::Playing => {
                    let (p, _) = self.engine.position();
                    self.engine.stop();
                    self.play = Play::Paused(p);
                    self.playhead = Some(p);
                }
            },
            Action::PlayFromCursor => self.start_playing(),
            Action::Stop => self.stop(),
            Action::Repeat => {
                self.repeat = !self.repeat;
                self.engine.set_repeat(self.repeat);
                if self.repeat {
                    self.selection_done();
                }
            }
            Action::Follow => {
                self.follow = !self.follow;
                self.say(if self.follow {
                    "view follows playback"
                } else {
                    "view locked"
                });
                if self.play == Play::Playing {
                    self.follow_playhead();
                }
            }
            Action::Exact => self.toggle_exact(),
            Action::Restart => {
                let playing = self.play == Play::Playing;
                if !(playing && self.region_is_sel) {
                    self.step_cursor(-self.len, false);
                }
                if playing {
                    self.play_at(self.region.0, self.region);
                }
            }
            Action::ToStart => self.step_cursor(-self.len, false),
            Action::ToEnd => self.step_cursor(self.len, false),
            Action::Cells(n, ext) => {
                // A cell, but never less than a sample.
                let d = (self.spp * 2.0).max(1.0);
                self.step_cursor(n as f64 * d, ext);
            }
            Action::Tenths(n, ext) => {
                let d = (self.span() / 10.0).max(1.0);
                self.step_cursor(n as f64 * d, ext);
            }
            Action::Samplewise(n, ext) => self.step_cursor(n as f64, ext),
            Action::Skip(n) => {
                let d = n as f64 * (self.span() / 10.0).max(1.0);
                if let (Play::Playing, Some(p)) = (self.play, self.playhead) {
                    let (a, b) = self.region;
                    self.play_at((p + d).clamp(a, b), self.region);
                } else {
                    self.step_cursor(d, false);
                }
            }
            Action::CursorToPlayhead => {
                if let Some(p) = self.playhead {
                    let playing = self.play;
                    self.play = Play::Stopped; // keep a paused position
                    self.move_cursor(p.round(), false);
                    self.play = playing;
                }
            }
            Action::Visual => {
                self.recall_cursor();
                self.visual = !self.visual;
                if self.visual && self.sel.is_none() {
                    self.anchor = self.cursor;
                }
            }
            Action::SwapEnds => {
                if self.sel.is_some() {
                    std::mem::swap(&mut self.cursor, &mut self.anchor);
                    self.show(self.cursor as f64);
                }
            }
            Action::SelectAll => {
                self.anchor = 0;
                self.cursor_shown = true;
                self.cursor = self.len as u64;
                self.sel = Some((0, self.cursor));
                self.selection_done();
            }
            Action::Escape => {
                if self.sel.is_none() && !self.visual {
                    (self.cursor, self.anchor) = (0, 0);
                    self.cursor_shown = false;
                }
                self.visual = false;
                if let Some((a, _)) = self.sel.take() {
                    self.cursor = a;
                    self.anchor = a;
                }
                self.settle_at = None;
                self.release_region();
            }
            Action::Goto => self.prompt = Some(String::new()),
            Action::Zoom(f) => self.zoom(f, self.zoom_anchor()),
            Action::ZoomFit => self.zoom(f64::INFINITY, 0.0),
            Action::ZoomSelection => {
                if let Some((a, b)) = self.sel {
                    self.fit = false;
                    self.spp = (b - a) as f64 * 1.05 / self.dots();
                    self.start = a as f64 - (b - a) as f64 * 0.025;
                    self.clamp_view();
                }
            }
            Action::ScrollTime(n) => self.scroll_time(n as f64 * self.span() / 10.0),
            Action::ScrollLanes(n) => self.scroll_lanes(n),
            Action::Focus(n) => {
                let last = self.lanes.len() as i32 - 1;
                self.focus = (self.focus as i32 + n).clamp(0, last) as usize;
                self.show_focus();
            }
            Action::Mute => self.toggle_mute(self.focus),
            Action::Solo => self.toggle_solo(self.focus),
            Action::MuteFile => {
                let on = !self.file_lanes().all(|l| l.mute);
                self.file_lanes().for_each(|l| l.mute = on);
                self.update_audible();
            }
            Action::SoloFile => {
                let on = !self.file_lanes().all(|l| l.solo);
                self.file_lanes().for_each(|l| l.solo = on);
                self.update_audible();
            }
            Action::ClearMuteSolo => {
                for l in &mut self.lanes {
                    (l.mute, l.solo) = (false, false);
                }
                self.update_audible();
            }
            Action::Height(n) => {
                let h = self.lanes[self.focus].height as i32 + n;
                self.set_height(self.focus, h);
                self.show_focus();
            }
            Action::HeightAll(n) => {
                for i in 0..self.lanes.len() {
                    self.set_height(i, self.lanes[i].height as i32 + n);
                }
                self.show_focus();
            }
            Action::HeightAuto | Action::HeightActive => {
                self.auto_height = true;
                self.shrink_silent = a == Action::HeightActive;
            }
            Action::Volume(d) => {
                self.volume = (self.volume + d).clamp(-40.0, 20.0);
                self.engine.set_gain(10f32.powf(self.volume / 20.0));
            }
            Action::View => self.next_view(false),
            Action::ViewFile => self.next_view(true),
            Action::Axis if self.lanes[self.focus].view == View::Xy => {
                self.xy_turned = !self.xy_turned;
                self.say(if self.xy_turned {
                    "x/y turned by 45°: mono is upright"
                } else {
                    "x/y: left is across, right is up"
                });
            }
            Action::Bright(d) if self.lanes[self.focus].view == View::Xy => {
                self.xy_gain = (self.xy_gain + d.signum() * 6.0).clamp(0.0, 60.0);
                self.say(&format!("x/y enlarged by {:.0} dB", self.xy_gain));
            }
            Action::XyTime(d) => {
                self.xy_time = match d {
                    0 => XY_START,
                    _ => self.xy_time.saturating_add_signed(d as isize),
                }
                .min(XY_MS.len() - 1);
                self.say(&format!("x/y shows {} ms", XY_MS[self.xy_time]));
            }
            Action::Axis => {
                self.log_axis = !self.log_axis;
                self.say(if self.log_axis {
                    "logarithmic frequency axis"
                } else {
                    "linear frequency axis"
                });
            }
            Action::Bright(d) => {
                self.brightest = (self.brightest - d).clamp(-80.0, 0.0);
                let top = self.brightest;
                let text = format!(
                    "spectrogram from {:.0} to {top:.0} dB",
                    top - crate::ui::RANGE_DB
                );
                self.say(&text);
            }
            Action::Colors if !self.full_color_supported => {
                self.say("no 24-bit colour detected; if there is, start with --colors 24bit")
            }
            Action::Colors => {
                let (next, text) = match self.colors {
                    Colors::Auto => (Colors::Full, "24-bit colours, always"),
                    Colors::Full => (Colors::Few, "256 colours"),
                    Colors::Few => (Colors::Auto, "24-bit colours, 256 while rolling"),
                };
                self.colors = next;
                self.say(text);
            }
            Action::Help => self.help = true,
            Action::Quit => self.quit = true,
            Action::Suspend => self.signal = Some(libc::SIGTSTP),
            Action::Abort => self.signal = Some(libc::SIGQUIT),
        }
    }

    fn next_view(&mut self, file: bool) {
        let Lane { view, track, .. } = self.lanes[self.focus];
        let next = match view {
            View::Wave => View::Spectrum,
            View::Spectrum => View::Both,
            View::Both if self.tracks[track].wav.channels == 2 => View::Xy,
            View::Both | View::Xy => View::Wave,
        };
        if file || next == View::Xy || view == View::Xy {
            self.file_lanes().for_each(|l| l.view = next);
        } else {
            self.lanes[self.focus].view = next;
        }
    }

    /// The part of the timeline to show in x/y plots: what was just played,
    /// else the selection, else what follows the cursor.
    pub fn xy_range(&self) -> (f64, f64) {
        let window = XY_MS[self.xy_time] as f64 / 1000.0 * self.rate;
        match (self.playhead, self.sel) {
            (Some(p), _) if self.play == Play::Playing => (p - window, p),
            (_, Some((a, b))) => (a as f64, b as f64),
            (Some(p), _) => (p - window, p),
            _ => (self.cursor as f64, self.cursor as f64 + window),
        }
    }

    fn toggle_exact(&mut self) {
        if let Some((start, spp)) = self.unzoomed.take() {
            (self.start, self.spp) = (start, spp);
            self.fit = false;
            self.clamp_view();
            if self.cursor_shown {
                self.show(self.cursor as f64);
            }
        } else {
            self.unzoomed = Some((self.start, self.spp));
            self.fit = false;
            let at = match self.playhead {
                Some(p) if self.following() => p,
                _ if self.cursor_shown => self.cursor as f64,
                _ => self.start + self.span() / 2.0,
            };
            self.spp = 1.0 / MAX_DOTS_PER_SAMPLE;
            self.start = at - self.span() / 2.0;
            self.clamp_view();
        }
    }

    pub fn exact_shown(&self) -> bool {
        self.unzoomed.is_some()
    }

    /// All channels of the focused file.
    fn file_lanes(&mut self) -> impl Iterator<Item = &mut Lane> {
        let track = self.lanes[self.focus].track;
        self.lanes.iter_mut().filter(move |l| l.track == track)
    }

    fn toggle_mute(&mut self, i: usize) {
        self.lanes[i].mute ^= true;
        self.update_audible();
    }

    fn toggle_solo(&mut self, i: usize) {
        self.lanes[i].solo ^= true;
        self.update_audible();
    }

    fn set_height(&mut self, lane: usize, h: i32) {
        self.auto_height = false;
        self.lanes[lane].height = h.clamp(MIN_LANE as i32, 200) as u16;
    }

    fn hit(&self, p: Position) -> Option<Hit> {
        self.hits
            .iter()
            .rev()
            .find(|(r, _)| r.contains(p))
            .map(|(_, h)| *h)
    }

    pub fn mouse(&mut self, m: MouseEvent) {
        let p = Position::new(m.column, m.row);
        self.mouse = p;
        let hit = self.hit(p);
        let hover = match (hit, self.drag) {
            (_, Some(Drag::Edge { lane, .. })) => Some(lane),
            (Some(Hit::Edge(i)), _) => Some(i),
            _ => None,
        };
        if hover != self.hover {
            self.hover = hover;
            self.dirty = true;
        }
        let over = matches!(hit, Some(Hit::Wave(i)) if self.lanes[i].view.has_spectrum());
        self.dirty |= over || self.reading.is_some();
        if m.kind == MouseEventKind::Moved {
            return;
        }
        self.dirty = true;
        if self.help {
            if let MouseEventKind::Down(_) = m.kind {
                self.help = false;
                self.help_search = None;
            }
            return;
        }
        let ctrl = m.modifiers.contains(KeyModifiers::CONTROL);
        let shift = m.modifiers.contains(KeyModifiers::SHIFT);
        let sideways = m
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let down = m.kind == MouseEventKind::ScrollDown;
                let dir = if down { 1 } else { -1 };
                if hit == Some(Hit::Volume) {
                    self.act(Action::Volume(-dir as f32));
                } else if ctrl {
                    self.zoom(
                        if down { 1.25 } else { 0.8 },
                        self.frame_at(m.column) as f64,
                    );
                } else if sideways {
                    self.scroll_time(dir as f64 * self.span() / 20.0);
                } else {
                    self.scroll_lanes(dir * 3);
                }
            }
            MouseEventKind::ScrollLeft => self.scroll_time(-self.span() / 20.0),
            MouseEventKind::ScrollRight => self.scroll_time(self.span() / 20.0),
            MouseEventKind::Down(MouseButton::Left) => self.press(m, hit, shift),
            MouseEventKind::Down(MouseButton::Right) => {
                if let Some(Hit::Wave(_)) = hit {
                    self.extend_to(self.frame_at(m.column));
                    self.drag = Some(Drag::Select);
                }
            }
            MouseEventKind::Drag(_) => match self.drag {
                Some(Drag::Select) => {
                    self.last_click = None;
                    self.move_cursor(self.frame_at(m.column) as f64, true)
                }
                Some(Drag::Edge { lane, y, height }) => {
                    self.set_height(lane, height as i32 + m.row as i32 - y as i32)
                }
                Some(Drag::Scrollbar) => self.scrollbar_to(m.column),
                None => {}
            },
            MouseEventKind::Up(_) => {
                if self.drag.take() == Some(Drag::Select) {
                    self.selection_done();
                }
            }
            _ => {}
        }
    }

    /// Move the nearer end of the selection, or start one at the cursor.
    fn extend_to(&mut self, to: u64) {
        if let Some((a, b)) = self.sel {
            self.anchor = if to.abs_diff(a) < to.abs_diff(b) {
                b
            } else {
                a
            };
        }
        self.move_cursor(to as f64, true);
    }

    fn press(&mut self, m: MouseEvent, hit: Option<Hit>, shift: bool) {
        match hit {
            Some(Hit::Button(a)) => self.act(a),
            Some(Hit::Mute(i)) => {
                self.focus = i;
                self.toggle_mute(i);
            }
            Some(Hit::Solo(i)) => {
                self.focus = i;
                self.toggle_solo(i);
            }
            Some(Hit::View(i)) => {
                self.focus = i;
                self.act(Action::View);
            }
            Some(Hit::Gutter(i)) => self.focus = i,
            Some(Hit::Edge(lane)) => {
                let height = self.lanes[lane].height;
                self.drag = Some(Drag::Edge {
                    lane,
                    y: m.row,
                    height,
                });
            }
            Some(Hit::Scrollbar) => {
                self.drag = Some(Drag::Scrollbar);
                self.scrollbar_to(m.column);
            }
            Some(Hit::Ruler) => {
                let f = self.frame_at(m.column) as f64;
                let inside = self
                    .sel
                    .is_some_and(|(a, b)| (a as f64..b as f64).contains(&f));
                if inside {
                    // Start within the selection but still stay in it.
                    let (a, b) = self.sel.unwrap();
                    self.region_is_sel = true;
                    self.play_at(f, (a as f64, b as f64));
                } else {
                    self.move_cursor(f, false);
                    self.start_playing();
                }
            }
            Some(Hit::Wave(i)) => {
                self.focus = i;
                self.visual = false;
                let f = self.frame_at(m.column);
                let cell = (m.column - self.wave.x) as i64;
                let near = |f: u64| (self.dot_of(f as f64).div_euclid(2) - cell).abs() <= 1;
                match self.sel {
                    _ if shift => self.extend_to(f),
                    Some((a, b)) if near(a) || near(b) => self.extend_to(f),
                    _ => self.move_cursor(f as f64, false),
                }
                let now = Instant::now();
                let double = self
                    .last_click
                    .take()
                    .is_some_and(|(t, p)| p == self.mouse && now - t < DOUBLE_CLICK);
                if double && !shift {
                    self.start_playing();
                } else {
                    self.last_click = Some((now, self.mouse));
                    self.drag = Some(Drag::Select);
                }
            }
            Some(Hit::Volume) | None => {}
        }
    }

    fn scrollbar_to(&mut self, x: u16) {
        let at = x.saturating_sub(self.wave.x) as f64 / self.wave.width.max(1) as f64 * self.len;
        self.scroll_time(at - self.span() / 2.0 - self.start);
    }
}

/// `h:m:s.frac`, `+s`, `-s` or `#sample`, as a timeline frame.
fn parse_time(text: &str, rate: f64, cursor: f64) -> Option<f64> {
    let text = text.trim();
    let secs = |t: &str| {
        let mut total = 0.0;
        for part in t.split(':') {
            let v: f64 = part
                .parse()
                .ok()
                .filter(|v: &f64| v.is_finite() && *v >= 0.0)?;
            total = total * 60.0 + v;
        }
        Some(total)
    };
    if let Some(n) = text.strip_prefix('#') {
        return n.parse::<u64>().ok().map(|n| n as f64);
    }
    if let Some(t) = text.strip_prefix('+') {
        return Some(cursor + secs(t)? * rate);
    }
    if let Some(t) = text.strip_prefix('-') {
        return Some(cursor - secs(t)? * rate);
    }
    Some(secs(text)? * rate)
}
