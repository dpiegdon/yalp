# yalp

A fast, read-only multitrack audio player for the terminal.

![yalp repeating a selection](docs/screenshot.png)

- Waveform and spectrogram per channel, zoom down to single samples
- X/y plot of stereo files, like on an oscilloscope
- Cursor, selection, repeat, mute and solo, by keyboard (vim-like) or mouse
- Several files play together as stacked tracks
- Reads WAV directly; converts anything else with ffmpeg, mpv, mplayer, vlc or sox

## Build

    sudo apt install cargo pkg-config libasound2-dev    # Rust 1.85 or newer
    cargo build --release

## Use

    target/release/yalp drums.wav bass.flac take3.mp3

It plays at once, unless started with `-n`. `Space` pauses, `q` quits, `?` shows
all keys.

If your terminal keeps Shift+wheel for itself, Alt+wheel scrolls through time
as well.

## Colors

Spectrograms use 24-bit color if `COLORTERM` announces it, but 256 colors while the view rolls with the playhead.
`C` switches by hand; `YALP_COLORS=24bit` or `YALP_COLORS=256` sets what to start with.

## Development

`cargo test` also runs the linter, clippy. To format the code before each commit:

    git config core.hooksPath .githooks

## License

[GPL-3.0-or-later](LICENSE)
