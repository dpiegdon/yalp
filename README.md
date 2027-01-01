# yalp

A fast, read-only multitrack audio player for the terminal.

![yalp playing a looped selection](docs/screenshot.png)

- Waveform and spectrogram per channel, zoom down to single samples
- Cursor, selection, loop, mute and solo, by keyboard (vim-like) or mouse
- Several files play together as stacked tracks
- Reads WAV directly; converts anything else with ffmpeg, mpv, mplayer, vlc or sox

## Build

    sudo apt install cargo pkg-config libasound2-dev    # Rust 1.85 or newer
    cargo build --release

## Use

    target/release/yalp drums.wav bass.flac take3.mp3

`Space` plays, `q` quits, `?` shows all keys.

If spectrograms look coarse, try `YALP_COLORS=24bit`. If your terminal keeps
Shift+wheel for itself, Alt+wheel scrolls through time as well.

## License

[GPL-3.0-or-later](LICENSE)
