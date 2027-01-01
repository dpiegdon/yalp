# yalp

A fast, read-only multitrack audio player for the terminal: waveforms, cursor,
selection, loop, mute and solo. It never changes your files.

    yalp drums.wav bass.flac take3.mp3

Several files open as stacked tracks, all starting at 0:00. WAV is used
directly; anything else is first converted to a temporary WAV by ffmpeg, mpv,
mplayer, vlc or sox, whichever works first. Sample rate and bit rate (of the
original file) are always shown; `~` marks a bit rate estimated from file size.

## Build

Needs Rust 1.85 or newer, `pkg-config` and the ALSA headers
(`apt install cargo pkg-config libasound2-dev`).

    cargo build --release     # target/release/yalp
    cargo test

## Use

Press `?` for all keys. The essentials:

- `Space` play/pause, `Enter` play from the cursor, `x` stop, `r` loop.
  With a selection, only the selection plays.
- `h` `l` move the cursor, `j` `k` pick a channel, `m` `s` mute and solo it.
- `v` then move, or Shift+move, or drag with the mouse: select.
- `+` `-` or Ctrl+wheel: zoom. `e`: jump to single samples with exact values, and back.
- `f`: view follows playback, or stays locked. Zoomed in to 10 s or less, the
  playhead stays centred and the wave scrolls past it.

The yellow number beside each channel is the exact sample at the cursor, as
stored in the file (8-bit samples are shown as -128..127).

Some terminals keep Shift+mouse or Ctrl+wheel for themselves. Alt+wheel also
scrolls through time, and every mouse action has a key.

## Not there yet

Spectrogram view. The idea: switchable per channel, drawn with half-block
characters in 256 colours, computed in the background for the visible part only.
