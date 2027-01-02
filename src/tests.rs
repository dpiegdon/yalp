//! Drives the whole application, minus terminal and sound device.

use crate::{app::*, peaks::Peaks, ui, wav::tests::wav_i16, Track};
use ratatui::{backend::TestBackend, crossterm::event::*, Terminal};
use std::sync::Arc;

struct Rig {
    app: App,
    term: Terminal<TestBackend>,
}

fn track(name: &str, ch: u16, rate: u32, s: &[i16]) -> Track {
    let wav = wav_i16(ch, rate, s);
    let peaks = Peaks::new(&wav);
    peaks.work(&wav);
    Track {
        name: name.into(),
        wav,
        peaks,
        origin: None,
    }
}

impl Rig {
    fn new(tracks: Vec<Track>, w: u16, h: u16) -> Rig {
        let mut r = Rig {
            app: App::new(Arc::new(tracks), ""),
            term: Terminal::new(TestBackend::new(w, h)).unwrap(),
        };
        r.draw();
        r
    }
    /// A 10 s stereo file at 1000 Hz, where sample n is n.
    fn ramp() -> Rig {
        // Leaves exactly 100 columns for the wave.
        let s: Vec<i16> = (0..20000).map(|i| (i / 2) as i16).collect();
        Rig::new(vec![track("ramp.wav", 2, 1000, &s)], 110, 24)
    }
    fn draw(&mut self) -> String {
        self.term.draw(|f| ui::draw(f, &mut self.app)).unwrap();
        let b = self.term.backend().buffer();
        b.content
            .chunks(b.area.width as usize)
            .map(|r| r.iter().map(|c| c.symbol()).collect::<String>() + "\n")
            .collect()
    }
    fn key(&mut self, code: KeyCode, m: KeyModifiers) {
        self.app.key(KeyEvent::new(code, m));
        self.draw();
    }
    fn keys(&mut self, s: &str) {
        for c in s.chars() {
            self.key(KeyCode::Char(c), KeyModifiers::NONE);
        }
    }
    fn mouse(&mut self, kind: MouseEventKind, x: u16, y: u16, modifiers: KeyModifiers) {
        self.app.mouse(MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers,
        });
        self.draw();
    }
    fn click(&mut self, x: u16, y: u16) {
        self.mouse(
            MouseEventKind::Down(MouseButton::Left),
            x,
            y,
            KeyModifiers::NONE,
        );
        self.mouse(
            MouseEventKind::Up(MouseButton::Left),
            x,
            y,
            KeyModifiers::NONE,
        );
    }
    fn goto(&mut self, t: &str) {
        self.keys("g");
        self.keys(t);
        self.key(KeyCode::Enter, KeyModifiers::NONE);
    }
}

const NONE: KeyModifiers = KeyModifiers::NONE;
/// First column of the wave for 16-bit files.
const X: u16 = 10;
const LEFT: MouseButton = MouseButton::Left;

#[test]
fn shows_file_info_and_exact_values() {
    let mut r = Rig::ramp();
    r.goto("1:0"); // past the end: clamps
    assert_eq!(r.app.cursor, 10000);
    r.goto("1.234");
    assert_eq!(r.app.cursor, 1234);
    let s = r.draw();
    assert!(s.contains("1 kHz · 16 bit · stereo · 32 kb/s"), "{s}");
    assert!(s.contains("1234 "), "{s}");
    r.keys("e");
    let s = r.draw();
    for n in 1232..1237 {
        assert!(s.contains(&format!(" {n}")), "{n} missing:\n{s}");
    }
    assert!(s.contains('●'));
    r.keys("e");
    assert_eq!(r.app.start, 0.0);
    r.goto("#77");
    r.goto("+1");
    assert_eq!(r.app.cursor, 1077);
}

#[test]
fn click_drag_and_extend() {
    let mut r = Rig::ramp();
    // 100 columns for 10000 frames.
    r.click(X + 10, 5);
    assert!((1000..1100).contains(&r.app.cursor), "{}", r.app.cursor);
    assert_eq!(r.app.sel, None);
    r.mouse(MouseEventKind::Down(LEFT), X + 20, 5, NONE);
    r.mouse(MouseEventKind::Drag(LEFT), X + 40, 6, NONE);
    r.mouse(MouseEventKind::Up(LEFT), X + 40, 6, NONE);
    let (a, b) = r.app.sel.unwrap();
    assert!((2000..2100).contains(&a) && (4000..4100).contains(&b));
    // Grab the left edge.
    r.mouse(MouseEventKind::Down(LEFT), X + 20, 5, NONE);
    r.mouse(MouseEventKind::Drag(LEFT), X + 30, 5, NONE);
    r.mouse(MouseEventKind::Up(LEFT), X + 30, 5, NONE);
    let (a2, b2) = r.app.sel.unwrap();
    assert!((3000..3100).contains(&a2) && b2 == b);
    // Right click extends the nearer end.
    r.mouse(MouseEventKind::Down(MouseButton::Right), X + 60, 5, NONE);
    r.mouse(MouseEventKind::Up(MouseButton::Right), X + 60, 5, NONE);
    assert_eq!(r.app.sel.unwrap().0, a2);
    assert!(r.app.sel.unwrap().1 >= 6000);
}

#[test]
fn vim_keys_select() {
    let mut r = Rig::ramp();
    r.keys("lll");
    assert_eq!((r.app.cursor, r.app.sel), (300, None));
    r.keys("vllh");
    assert_eq!(r.app.sel, Some((300, 400)));
    r.keys("oh"); // now move the start
    assert_eq!(r.app.sel, Some((200, 400)));
    r.key(KeyCode::Esc, NONE);
    assert_eq!((r.app.sel, r.app.visual, r.app.cursor), (None, false, 200));
    r.keys("LL");
    assert_eq!(r.app.sel, Some((200, 400)));
    r.key(KeyCode::Char('l'), KeyModifiers::ALT);
    assert_eq!((r.app.cursor, r.app.sel), (401, None));
    r.keys("j");
    assert_eq!(r.app.focus, 1);
    r.keys("a");
    assert_eq!(r.app.sel, Some((0, 10000)));
    r.keys("$^");
    assert_eq!((r.app.cursor, r.app.sel), (0, None));
    r.keys("$0");
    assert_eq!((r.app.cursor, r.app.sel), (0, None));
}

#[test]
fn zoom_keeps_the_place_under_the_pointer() {
    let mut r = Rig::ramp();
    let at = |r: &Rig| r.app.start + (70.0 * 2.0 + 0.5) * r.app.spp;
    let before = at(&r);
    for _ in 0..10 {
        r.mouse(MouseEventKind::ScrollUp, X + 70, 5, KeyModifiers::CONTROL);
    }
    assert!(r.app.spp < 10.0);
    assert!((at(&r) - before).abs() < 100.0, "{} {before}", at(&r));
    let start = r.app.start;
    r.mouse(MouseEventKind::ScrollDown, 50, 5, KeyModifiers::SHIFT);
    assert!(r.app.start > start);
    r.keys("z");
    assert_eq!((r.app.start, r.app.span()), (0.0, 10000.0));
    // Never beyond the limits, however often.
    r.keys(&"+".repeat(40));
    assert_eq!(r.app.spp, 1.0 / MAX_DOTS_PER_SAMPLE);
    r.keys(&"-".repeat(40));
    assert_eq!(r.app.span(), 10000.0);
}

#[test]
fn mute_solo_and_heights_by_mouse() {
    let mut r = Rig::ramp();
    let find = |r: &Rig, want: Hit| {
        r.app
            .hits
            .iter()
            .find(|(_, h)| *h == want)
            .map(|(r, _)| (r.x, r.y))
            .unwrap()
    };
    let (x, y) = find(&r, Hit::Solo(0));
    r.click(x + 1, y);
    assert!(r.app.audible(0) && !r.app.audible(1));
    let (x, y) = find(&r, Hit::Mute(0));
    r.click(x, y);
    assert!(!r.app.audible(0) && !r.app.audible(1));
    r.keys("u");
    assert!(r.app.audible(0) && r.app.audible(1));
    let (h, h1) = (r.app.lanes[0].height, r.app.lanes[1].height);
    let (_, y) = find(&r, Hit::Edge(0));
    r.mouse(MouseEventKind::Down(LEFT), 40, y, NONE);
    r.mouse(MouseEventKind::Drag(LEFT), 40, y + 3, NONE);
    r.mouse(MouseEventKind::Up(LEFT), 40, y + 3, NONE);
    assert_eq!(r.app.lanes[0].height, h + 3);
    assert_eq!(r.app.lanes[1].height, h1);
    r.keys("[[[[[[[[[[[[[[[[[");
    assert_eq!(r.app.lanes[0].height, MIN_LANE);
    r.keys("=");
    assert_eq!(r.app.lanes[0].height, h);
}

#[test]
fn many_lanes_scroll() {
    let t = (0..12)
        .map(|i| track(&format!("t{i}.wav"), 2, 8000, &[0; 4000]))
        .collect();
    let mut r = Rig::new(t, 80, 20);
    assert!(!r.draw().contains("t11.wav"));
    r.keys(&"j".repeat(30));
    assert_eq!(r.app.focus, 23);
    assert!(r.draw().contains("t11.wav"));
    r.keys(&"k".repeat(30));
    assert_eq!(r.app.vscroll, 0);
    r.mouse(MouseEventKind::ScrollDown, 40, 8, NONE);
    assert_eq!(r.app.vscroll, 3);
}

#[test]
fn different_rates_line_up() {
    // One second each: the peak in the middle must be in the same column.
    let spike = |n: usize| {
        let mut s = vec![0i16; n];
        s[n / 2] = 32767;
        s
    };
    let t = vec![
        track("a", 1, 8000, &spike(8000)),
        track("b", 1, 48000, &spike(48000)),
    ];
    let mut r = Rig::new(t, 119, 24);
    r.goto("0.5");
    assert_eq!(r.app.cursor, 24000);
    let s = r.draw();
    assert_eq!(s.matches("32767").count(), 2, "{s}");
}

#[test]
fn survives_any_size_and_zoom() {
    let mut r = Rig::ramp();
    for (w, h) in [(1, 1), (29, 7), (30, 8), (80, 24), (300, 90)] {
        r.term = Terminal::new(TestBackend::new(w, h)).unwrap();
        r.draw();
        for k in ["+++++++", "e", "e", "z", "$", "e", "?", "q", "-", "0"] {
            r.keys(k);
        }
    }
    let mut one = Rig::new(vec![track("one", 1, 48000, &[5])], 80, 24);
    one.keys("+e-evlZz$");
}

/// Select columns `a..b` with the mouse.
fn drag(r: &mut Rig, a: u16, b: u16) {
    r.mouse(MouseEventKind::Down(LEFT), X + a, 5, NONE);
    r.mouse(MouseEventKind::Drag(LEFT), X + b, 5, NONE);
    r.mouse(MouseEventKind::Up(LEFT), X + b, 5, NONE);
}

#[test]
fn selection_takes_effect_while_playing() {
    let sel = |r: &Rig| r.app.sel.map(|(a, b)| (a as f64, b as f64)).unwrap();
    let mut r = Rig::ramp();
    r.keys(" ");
    drag(&mut r, 40, 60);
    assert_eq!(r.app.region, (0.0, 10000.0)); // not repeating: play on
    r.keys("r");
    assert_eq!((r.app.region, r.app.playhead), (sel(&r), Some(sel(&r).0)));
    for (a, b) in [(10, 20), (70, 90)] {
        drag(&mut r, a, b);
        assert_eq!((r.app.region, r.app.playhead), (sel(&r), Some(sel(&r).0)));
    }
    // Still inside after moving an end: no jump.
    r.app.playhead = Some(8000.0);
    r.keys("H");
    assert_ne!(r.app.region, sel(&r));
    r.app
        .settle(std::time::Instant::now() + std::time::Duration::from_secs(1));
    assert_eq!((r.app.region, r.app.playhead), (sel(&r), Some(8000.0)));
    // Escape lets go of it, without interrupting playback.
    r.key(KeyCode::Esc, NONE);
    assert_eq!(r.app.sel, None);
    assert_eq!(
        (r.app.region, r.app.playhead),
        ((0.0, 10000.0), Some(8000.0))
    );
    assert_eq!(r.app.play, Play::Playing);
}

#[test]
fn losing_the_selection_ends_its_repetition() {
    let whole = (0.0, 10000.0);
    let click = |r: &mut Rig| r.click(X + 80, 5);
    let step = |r: &mut Rig| r.keys("l");
    let goto = |r: &mut Rig| r.goto("9");
    for lose in [click as fn(&mut Rig), step, goto] {
        for keys in [" ", "r "] {
            let mut r = Rig::ramp();
            drag(&mut r, 40, 60);
            r.keys(keys);
            r.app.settle(std::time::Instant::now());
            let (a, b) = r.app.sel.unwrap();
            assert_eq!(r.app.region, (a as f64, b as f64));
            lose(&mut r);
            r.app.settle(std::time::Instant::now());
            assert_eq!((r.app.sel, r.app.region), (None, whole));
            // And plays on from where it is.
            let at = (r.app.play, r.app.playhead);
            assert_eq!(at, (Play::Playing, Some(a as f64)));
        }
    }
    // While the button is down it may still become a new selection, which
    // then replaces the old one.
    let mut r = Rig::ramp();
    drag(&mut r, 40, 60);
    r.keys(" ");
    let old = r.app.region;
    r.mouse(MouseEventKind::Down(MouseButton::Left), X + 70, 5, NONE);
    r.app.settle(std::time::Instant::now());
    assert_eq!((r.app.sel, r.app.region), (None, old));
    r.mouse(MouseEventKind::Drag(LEFT), X + 90, 5, NONE);
    r.mouse(MouseEventKind::Up(LEFT), X + 90, 5, NONE);
    let (a, b) = r.app.sel.unwrap();
    assert_eq!(r.app.region, (a as f64, b as f64));
}

#[test]
fn double_click_plays_from_there() {
    let mut r = Rig::ramp();
    r.click(X + 30, 5);
    r.click(X + 50, 5);
    assert_eq!(r.app.play, Play::Stopped, "two places");
    r.click(X + 50, 5);
    let at = Some(r.app.cursor as f64);
    assert_eq!((r.app.play, r.app.playhead), (Play::Playing, at));
    assert_eq!(r.app.region, (0.0, 10000.0));
    // A third click is a new first one.
    r.app.playhead = Some(9000.0);
    r.click(X + 50, 5);
    assert_eq!(r.app.playhead, Some(9000.0));
    // Inside of a selection that is playing: lets go of it.
    drag(&mut r, 40, 60);
    r.keys("r\n");
    r.click(X + 52, 5);
    r.click(X + 52, 5);
    let at = Some(r.app.cursor as f64);
    assert_eq!((r.app.sel, r.app.playhead), (None, at));
    assert_eq!(r.app.region, (0.0, 10000.0));
    // Two slow clicks are not one.
    r.keys("x");
    r.click(X + 20, 5);
    std::thread::sleep(std::time::Duration::from_millis(450));
    r.click(X + 20, 5);
    assert_eq!(r.app.play, Play::Stopped);
}

#[test]
fn escape_clears_selection_then_cursor() {
    let mut r = Rig::ramp();
    drag(&mut r, 40, 60);
    let a = r.app.sel.unwrap().0;
    r.key(KeyCode::Esc, NONE);
    assert_eq!(
        (r.app.sel, r.app.cursor, r.app.cursor_shown),
        (None, a, true)
    );
    assert!(r.draw().contains('▼'));
    r.key(KeyCode::Esc, NONE);
    assert!(!r.app.cursor_shown);
    let s = r.draw();
    assert!(!s.contains('▼') && s.contains("no cursor"), "{s}");
    // Playing starts at the beginning, and the cursor stays away.
    r.keys(" ");
    assert_eq!((r.app.playhead, r.app.cursor_shown), (Some(0.0), false));
    r.keys("x");
    // Moving it brings it back in view, as does a click.
    r.keys("+++");
    r.key(KeyCode::PageDown, NONE);
    let start = r.app.start;
    assert!(start > 0.0);
    r.keys("l");
    assert!(r.app.cursor_shown && r.app.cursor as f64 > start && r.app.start == start);
    r.key(KeyCode::Esc, NONE);
    r.click(X + 50, 5);
    assert!(r.app.cursor_shown);
}

#[test]
fn skip_depends_on_zoom() {
    let mut r = Rig::ramp();
    r.keys(" .");
    assert_eq!(r.app.playhead, Some(1000.0)); // a tenth of 10 s
    r.keys("++.");
    assert_eq!(r.app.playhead, Some(1250.0));
    r.keys(",,,,,,,");
    assert_eq!(r.app.playhead, Some(0.0));
    r.keys("x.");
    assert_eq!((r.app.cursor, r.app.playhead), (250, None));
}

#[test]
fn spectrogram_shows_tones_where_they_belong() {
    use ratatui::style::Color;
    let n = 48000;
    let tone = |f: f64, i: usize| {
        ((i as f64 * f * std::f64::consts::TAU / 48000.0).sin() * 20000.0) as i16
    };
    // Left: 1 kHz. Right: silence, then 10 kHz.
    let s: Vec<i16> = (0..n)
        .flat_map(|i| {
            let right = if i < n / 2 { 0 } else { tone(10000.0, i) };
            [tone(1000.0, i), right]
        })
        .collect();
    let mut r = Rig::new(vec![track("t", 2, 48000, &s)], 110, 40);
    let wait = |r: &mut Rig| {
        r.draw();
        while r.app.spectrum.pending() {
            r.app.tick();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        r.draw();
    };
    // The brightest pixel in a column of a lane: colour and screen row.
    let brightest = |r: &Rig, lane: usize, cx: u16| {
        let top = 2 + r.app.lane_row(lane);
        let b = r.term.backend().buffer();
        (top..top + r.app.lanes[lane].height)
            .flat_map(|y| [(y, b[(X + cx, y)].fg), (y, b[(X + cx, y)].bg)])
            .filter_map(|(y, c)| match c {
                Color::Indexed(i) => Some((i, y)),
                Color::Rgb(_, g, _) => Some((g, y)),
                _ => None,
            })
            .max()
            .unwrap()
    };
    r.keys("T");
    wait(&mut r);
    let text = r.draw();
    let row = |label: &str, nth: usize| {
        text.lines()
            .enumerate()
            .filter(|(_, l)| l.chars().skip(10).collect::<String>().starts_with(label))
            .nth(nth)
            .unwrap()
            .0 as u16
    };
    assert!(brightest(&r, 0, 30).1.abs_diff(row("1k", 0)) <= 1, "{text}");
    assert!(
        brightest(&r, 1, 80).1.abs_diff(row("10k", 1)) <= 1,
        "{text}"
    );
    assert!(
        [0, 16].contains(&brightest(&r, 1, 20).0),
        "silence is black"
    );
    // What the mouse points at is named. The tone is at -4.3 dB.
    let y = brightest(&r, 1, 80).1;
    r.mouse(MouseEventKind::Moved, X + 80, y, NONE);
    let reading = r.app.reading.clone().unwrap();
    assert!(
        reading.ends_with("-4 dB") || reading.ends_with("-5 dB"),
        "{reading}"
    );
    // Linear: 10 of 24 kHz is a bit below the middle.
    r.keys("y");
    let (top, h) = (2 + r.app.lane_row(1), r.app.lanes[1].height);
    let want = top as f64 + h as f64 * (1.0 - 10.0 / 24.0);
    assert!((brightest(&r, 1, 80).1 as f64 - want).abs() <= 1.5);
    // Any combination of views, zoom and size has to hold up.
    for k in [
        "T",
        "t",
        "+++",
        "e",
        "z",
        "y",
        "{{{{{{{{{{{{",
        "a",
        "m",
        ">>",
        "<",
        "T",
        "T",
        "=",
    ] {
        r.keys(k);
        wait(&mut r);
    }
}

#[test]
fn mute_whole_file() {
    let t = |n| track(n, 2, 8000, &[0; 4000]);
    let mut r = Rig::new(vec![t("a"), t("b")], 80, 40);
    let muted = |r: &Rig| r.app.lanes.iter().map(|l| l.mute).collect::<Vec<_>>();
    // One channel muted already: still mutes the whole file, and only that.
    r.keys("jjmM");
    assert_eq!(muted(&r), [false, false, true, true]);
    r.keys("jM");
    assert_eq!(muted(&r), [false; 4]);
    r.keys("Mu");
    assert_eq!(muted(&r), [false; 4]);
}

#[test]
fn help_search() {
    use ratatui::style::Color;
    let lit = |r: &Rig| {
        let b = r.term.backend().buffer();
        let on = b.content.iter().filter(|c| c.bg == Color::Indexed(228));
        on.map(|c| c.symbol()).collect::<String>()
    };
    for (w, h) in [(110, 60), (80, 24), (60, 12)] {
        let mut r = Rig::new(vec![track("a", 1, 8000, &[0; 4000])], w, h);
        r.keys("?/ZOOM I");
        assert_eq!(lit(&r), "zoom i", "{w}x{h}");
        assert!(r.draw().contains("1 found"));
        r.key(KeyCode::Backspace, NONE);
        r.keys("q?"); // just text here
        assert_eq!(
            (r.app.help, r.app.quit, lit(&r).as_str()),
            (true, false, "")
        );
        for end in [KeyCode::Enter, KeyCode::Esc] {
            r.key(end, NONE);
            assert!(r.app.help && r.app.help_search.is_none());
            r.keys("/");
            assert_eq!(r.app.help_search.as_deref(), Some(""));
        }
        r.key(KeyCode::Esc, NONE);
        r.key(KeyCode::Esc, NONE);
        assert!(!r.app.help);
    }
}

#[test]
fn silenced_channels_shrink() {
    let t = |n| track(n, 2, 8000, &[0; 4000]);
    let mut r = Rig::new(vec![t("a"), t("b")], 80, 40);
    let heights = |r: &Rig| r.app.lanes.iter().map(|l| l.height).collect::<Vec<_>>();
    let equal = heights(&r);
    r.keys("M"); // plain automatic heights do not care
    assert_eq!(heights(&r), equal);
    r.key(KeyCode::Char('='), KeyModifiers::ALT);
    let h = heights(&r);
    assert_eq!(h[..2], [MIN_LANE; 2]);
    assert!(h[2] > equal[2] && h[2].abs_diff(h[3]) <= 1);
    assert_eq!(h.iter().sum::<u16>(), equal.iter().sum::<u16>());
    // It follows what can be heard.
    r.keys("us");
    let h = heights(&r);
    assert!(h[0] > 20 && h[1..] == [MIN_LANE; 3]);
    r.keys("sMjjM"); // everything muted
    assert_eq!(heights(&r), equal);
    r.keys("M=");
    assert_eq!(heights(&r), equal);
}

#[test]
fn shift_applies_to_the_file() {
    let t = |n| track(n, 2, 8000, &[0; 4000]);
    let mut r = Rig::new(vec![t("a"), t("b")], 80, 40);
    r.keys("jjsST");
    let lanes = |r: &Rig| {
        r.app
            .lanes
            .iter()
            .map(|l| (l.solo, l.view))
            .collect::<Vec<_>>()
    };
    let (a, b) = ((false, View::Wave), (true, View::Spectrum));
    assert_eq!(lanes(&r), [a, a, b, b]);
    assert!(!r.app.audible(0) && r.app.audible(2) && r.app.audible(3));
    r.keys("S");
    assert!(r.app.lanes.iter().all(|l| !l.solo));
}

#[test]
fn restart_button() {
    let mut r = Rig::ramp();
    // Not playing: just go to the start.
    r.goto("5");
    r.click(1, 0);
    assert_eq!((r.app.cursor, r.app.play), (0, Play::Stopped));
    // Playing from the middle: back to the start, and play on.
    r.goto("5");
    r.keys(" ");
    r.click(1, 0);
    assert_eq!((r.app.playhead, r.app.play), (Some(0.0), Play::Playing));
    // Playing a selection: to its start, and keep it.
    r.keys("x");
    r.goto("5");
    r.keys("LL \u{2e}R");
    assert_eq!(
        (r.app.sel, r.app.playhead),
        (Some((5000, 5200)), Some(5000.0))
    );
}

#[test]
fn heights_with_alt() {
    let mut r = Rig::ramp();
    let h = |r: &Rig| [r.app.lanes[0].height, r.app.lanes[1].height];
    let [a, b] = h(&r);
    r.key(KeyCode::Char('j'), KeyModifiers::ALT);
    assert_eq!(h(&r), [a + 1, b]);
    r.key(KeyCode::Up, KeyModifiers::ALT);
    r.key(KeyCode::Char('K'), KeyModifiers::ALT | KeyModifiers::SHIFT);
    assert_eq!((h(&r), r.app.focus), ([a - 1, b - 1], 0));
}

#[test]
fn switch_colors() {
    let mut r = Rig::ramp();
    (r.app.full_color_supported, r.app.colors) = (true, Colors::Auto);
    for next in [Colors::Full, Colors::Few, Colors::Auto] {
        r.keys("C");
        assert_eq!(r.app.colors, next);
    }
    (r.app.full_color_supported, r.app.colors) = (false, Colors::Few);
    r.keys("C");
    assert_eq!(r.app.colors, Colors::Few);
    assert!(r.draw().contains("--colors 24bit"));
}

#[test]
fn xy_plot() {
    // First half: the same on both sides. Second half: opposite.
    let s: Vec<i16> = (0..8000)
        .flat_map(|i| {
            let v = ((i as f32 * 0.3).sin() * 32000.0) as i16;
            [v, if i < 4000 { v } else { -v }]
        })
        .collect();
    let mono = track("mono", 1, 8000, &[0; 8000]);
    let mut r = Rig::new(vec![track("a", 2, 8000, &s), mono], 110, 40);
    let views = |r: &Rig| r.app.lanes.iter().map(|l| l.view).collect::<Vec<_>>();
    r.keys("ttt");
    assert_eq!(views(&r), [View::Xy, View::Xy, View::Wave]);
    // Where the trace is: columns of its first and last row, and its rows.
    let trace = |r: &mut Rig| {
        r.draw();
        let area = r.app.wave;
        let b = r.term.backend().buffer();
        let end = r.app.lane_row(2) - 1 + area.y;
        let rows: Vec<(u16, u16, u16)> = (area.y..end)
            .filter_map(|y| {
                let on = |x: &u16| {
                    ('\u{2801}'..='\u{28ff}').contains(&b[(*x, y)].symbol().chars().next().unwrap())
                };
                let x: Vec<u16> = (area.x..area.right()).filter(on).collect();
                Some((y, *x.first()?, *x.last()?))
            })
            .collect();
        (rows[0], *rows.last().unwrap(), rows.len() as u16)
    };
    // Mono rises to the right, and is about as high as wide.
    let (up, down, n) = trace(&mut r);
    assert!(up.1 > down.2 + 15, "{up:?} {down:?}");
    assert!((up.2 - down.1).abs_diff(2 * n) <= 3, "{up:?} {down:?} {n}");
    // Turned, it is upright.
    r.keys("y");
    let (up, down, _) = trace(&mut r);
    assert!(up.1.abs_diff(down.1) <= 1, "{up:?} {down:?}");
    assert!(r.app.log_axis);
    // Opposite channels fall to the right, or lie flat.
    r.goto("0.7");
    assert_eq!(trace(&mut r).2, 1);
    r.keys("y");
    let (up, down, _) = trace(&mut r);
    assert!(up.2 + 15 < down.1, "{up:?} {down:?}");
    // A selection is shown as a whole: here, both.
    r.keys("a");
    let (up, down, _) = trace(&mut r);
    assert!(up.1 + 15 < up.2 && down.1 + 15 < down.2);
    // Without one, Alt+, and Alt+. say how much.
    r.keys("0");
    let mut length = |key, times| {
        for _ in 0..times {
            r.key(KeyCode::Char(key), KeyModifiers::ALT);
        }
        let (a, b) = r.app.xy_range();
        assert_eq!((a, r.app.cursor), (0.0, 0));
        b / r.app.rate * 1000.0
    };
    assert_eq!(length('.', 0), 50.0);
    assert_eq!(length('.', 1), 100.0);
    assert_eq!(length(',', 2), 20.0);
    assert_eq!(length(',', 20), 1.0);
    assert_eq!(length('/', 1), 50.0);
    assert_eq!(length('.', 20), 2000.0);
    for (w, h) in [(110, 40), (60, 60)] {
        r.term.backend_mut().resize(w, h);
        for _ in 0..2 {
            r.keys("yh");
            assert!(r.draw().contains("2.0 s"));
        }
    }
    // Enlarged beyond the edges, at any size, and on either channel.
    r.keys(">>>>jy<y");
    for (w, h) in [(30, 7), (31, 12), (200, 20), (60, 90)] {
        r.term.backend_mut().resize(w, h);
        r.draw();
    }
    r.keys("t");
    assert_eq!(views(&r), [View::Wave; 3]);
    // One channel has nothing to plot against.
    r.keys("jttt");
    assert_eq!(views(&r), [View::Wave; 3]);
}

#[test]
fn few_colors_while_rolling() {
    // 30 s, of which more than 10 are shown.
    let mut r = Rig::new(vec![track("a", 1, 1000, &[0; 30000])], 110, 24);
    (r.app.full_color_supported, r.app.colors) = (true, Colors::Auto);
    r.keys("t ");
    assert!(r.app.draw_full_color(), "turning pages");
    r.keys("++++");
    assert!(!r.app.draw_full_color(), "rolling");
    r.keys("f");
    assert!(r.app.draw_full_color(), "locked view");
    r.keys("f ");
    assert!(r.app.draw_full_color(), "paused");
    r.keys(" ");
    assert!(!r.app.draw_full_color(), "rolling again");
    r.keys("C");
    assert!(r.app.draw_full_color(), "always");
    // All of a short file is shown: nothing rolls.
    let mut r = Rig::ramp();
    r.app.colors = Colors::Auto;
    r.keys("t ");
    assert!(r.app.draw_full_color());
}

#[test]
fn signals_from_anywhere() {
    for before in ["", "g12", "?", "?/x"] {
        let mut r = Rig::ramp();
        r.keys(before);
        r.key(KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(r.app.signal.take(), Some(libc::SIGTSTP), "{before}");
        r.key(KeyCode::Char('4'), KeyModifiers::CONTROL);
        assert_eq!(r.app.signal, Some(libc::SIGQUIT), "{before}");
        assert!(!r.app.quit);
    }
}

/// Every mouse-reachable action has to be reachable from the keyboard too.
#[test]
fn buttons_have_keys() {
    let r = Rig::ramp();
    for (_, h) in &r.app.hits {
        if let Hit::Button(a) = h {
            let found =
                (' '..='~').any(|c| key_action(&KeyEvent::new(KeyCode::Char(c), NONE)) == Some(*a));
            assert!(found, "{a:?}");
        }
    }
}

/// Clippy finds nothing to complain about.
#[test]
fn lint() {
    let cargo = |args: &[&str]| {
        std::process::Command::new(env!("CARGO"))
            .args(args)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
    };
    if !cargo(&["clippy", "--version"]).is_ok_and(|o| o.status.success()) {
        eprintln!("clippy is not installed");
        return;
    }
    let out = cargo(&["clippy", "-q", "--all-targets", "--", "-D", "warnings"]).unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
}
