# Changelog

## 2.0.0 - 2027-01-02

### Changed
- Playback starts at once. `-n` or `--noautoplay` prevents that
- The options `--colors` and `--converter` replace the environment variables
  `YALP_COLORS` and `YALP_CONVERTER`, which have no effect any more

### Added
- Long FLAC and MP3 files open several times faster: several ffmpegs decode a
  part each. Where the parts meet they are compared, and if they are not
  exactly the same there, the file is converted in one go as before

## 1.2.0 - 2027-01-01

### Added
- Double click plays from there

### Fixed
- Clearing a selection with a click or by moving the cursor lets playback go on
  beyond it, as Escape does

## 1.1.0 - 2027-01-01

### Added
- `t` has a fourth view for stereo files: an x/y plot of left against right.
  There, `y` turns it by 45°, `<` `>` scale it, and `Alt+,` `Alt+.` set how
  much time it shows (`Alt+/`: the default)

## 1.0.0 - 2027-01-01

### Changed
- Spectrograms use 256 colours whenever the view rolls with the playhead, and
  24-bit otherwise. This replaces the detection of slow terminals, which did
  not work inside tmux
- `C` steps through 24-bit unless rolling, always 24-bit, and 256 colours;
  `YALP_COLORS=24bit` means always

## 0.5.0 - 2027-01-01

### Added
- On a slow terminal, spectrograms use 256 colours while moving, and 24-bit
  again when paused

## 0.4.0 - 2027-01-01

### Changed
- `T` changes the view of the focused file, not of all files
- The `|◄` button restarts what is playing
- Loop is now called Repeat, and Samples is called Exact

### Added
- `Ctrl+Z` suspends; `bg` plays on without a screen, `fg` returns
- `Ctrl+\` quits with SIGQUIT
- `S` solos all channels of a file
- `R` restarts what is playing
- `C` switches between 256 and 24-bit colours
- `Alt+j`/`k` and `Alt+J`/`K` change channel heights

### Fixed
- SIGQUIT during conversion no longer leaves temporary files behind

## 0.3.0 - 2027-01-01

### Changed
- `M` mutes all channels of a file; clearing all mutes and solos is now `u`

### Added
- `Alt+=` enlarges audible channels and shrinks silenced ones
- `/` searches the help
- Several input files are converted in parallel

### Fixed
- No longer hangs when a converter does, e.g. vlc on a text file

## 0.2.0 - 2027-01-01

First release.

- Multitrack playback with mute, solo, selection, loop and follow mode
- Waveform and spectrogram per channel, zoom down to single samples
- Keyboard (vim-like) and mouse control
- Reads WAV, converts other formats with installed tools
