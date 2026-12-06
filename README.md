# toview

A minimal video player with a Rust playback engine. It uses FFmpeg for demuxing and decoding and SDL2 for the window, input, and output. Open a local video file to start playback immediately. Press Space to toggle pause. Esc or the physical V/М key toggles the menu overlay in the upper-left corner and preserves the current playback state. Press the physical F/А key to toggle fullscreen, regardless of keyboard layout or Caps Lock. To quit, press the physical Q/Й key in any keyboard layout or use the window's close button.

The bundled FFmpeg build supports MP4/MOV, Matroska/WebM, AVI, and MPEG-TS. Common codecs include H.264, HEVC (including 10-bit HDR), AV1, VP8, VP9, AAC, Opus, AC-3, E-AC-3, TrueHD, and DTS. Dolby Vision streams play their HDR10 base layer; the enhancement layer is skipped. HDR10 and HLG content is tone-mapped to SDR with the BT.2390 curve: the 203 nit reference white stays close to SDR white and highlights up to the stream's peak are compressed above it.

Scroll over the video to zoom around the pointer; hold the middle mouse button and drag to move the picture. Zoom ranges from 0.1× to 16× in 1.1× wheel steps. Zoom and position are saved immediately per file. Press Backspace to fit and center the video in the window. A single left click toggles playback at once; double-clicking toggles fullscreen and leaves playback as it was before the first click.

Right-click to toggle the menu. Left-click the video or the menu button to toggle playback. The seekbar appears at the bottom when the menu is open. Hover over it to preview a timestamp and left-click to jump there.

While paused, Ctrl+Left and Ctrl+Right move one video frame backward or forward. The Left and Right arrow keys seek by 1 second. Hold Shift to seek by 5 seconds or Shift+Alt to seek by 30 seconds. At the boundaries, the arrow keys stop on the first or last frame. Home and End jump directly to the first and last frames, respectively, and pause playback.

In menu mode, click the three-line icon at the upper right or press the physical S/Ы key to toggle the extended menu. The controls work even when the menu is hidden, independently of keyboard layout and Caps Lock: 1/2 adjust brightness, 3/4 contrast, 5/6 gamma, and 7/8 saturation. Values start at zero, change one step at a time, and range from -100 to 100. Press 0 to reset these four picture settings without changing the sound. Physical X/Ч and C/С decrease and increase volume in 2.5% steps; Z/Я toggles mute. Keyboard volume and mute buttons work when delivered by SDL. Ctrl+C cycles audio and video tracks together; A cycles audio tracks.

Physical O/Щ cycles video scaling through Nearest, Linear (the default), and Bicubic (through FFmpeg libswscale). The modes are listed vertically on the right side of the extended menu, the selected mode is outlined in white with a dark border so the frame stays visible on any picture, and the choice is saved per file.

Picture and audio settings are saved immediately per canonical file path in `~/.config/toview/saves/<sha256>/playback/settings.txt` and restored on the next opening. Picture controls operate on video pixels only: brightness adds value/100, contrast multiplies distance from 0.5 by 2^(value/100), gamma applies the exponent 2^(-value/100), and saturation multiplies distance from luminance by 2^(value/100). Channels are clamped to the displayable range; zero preserves the original frame exactly.

By default, the window stays open on the last frame. Use `--close-on-end=1`, `--close-on-end=on`, `--close-on-end=true`, or `-j` to close it automatically. Use `--close-on-end=0`, `--close-on-end=off`, `--close-on-end=false`, or `-J` to keep it open.

Errors are written to standard error by default. Use `--out-err=/path/to/log-file` to redirect the player's error output to a file; the file is replaced on each launch.

The player restores its window position and size across launches. The saved position is that of the video area, so a window manager that places the frame at the requested point and adds a title bar does not move the window down on every launch or on every return from fullscreen. After the window stops moving or resizing for 300 ms, it saves the normal window geometry as two space-separated integers per file in `~/.config/toview/saves/<sha256>/window/position.txt` and `size.txt`. The hash is SHA-256 of the canonical absolute file path. New files open at the video's native display size, centered on the monitor containing the pointer. Videos larger than four fifths of that monitor's usable width or height are scaled down to the largest size satisfying both limits while preserving aspect ratio. Videos smaller than 100 pixels on either axis are proportionally enlarged until both axes reach at least 100 pixels, unless the display limit prevents it.

## Building on Debian or Ubuntu

Install Rust with Cargo, then install the build tools and X11 headers listed below. If the static X11 archives are missing, the build script can download and extract the X11 packages into the Cargo build directory without administrator privileges.

```sh
sudo apt install build-essential binutils pkg-config curl xz-utils bzip2 nasm clang libclang-dev gettext \
  libx11-dev libxext-dev libxcb1-dev libxau-dev libxdmcp-dev x11proto-dev xtrans-dev
cargo build --release
./target/release/toview /path/to/video/file.mp4
```

On the first build, Cargo downloads the pinned source releases of FFmpeg, SDL2, and ALSA. The build also uses a pinned bindgen CLI and libclang to generate Rust bindings. The resulting binary includes those libraries, the X11 client, and the icon. The player needs access to an X11 or Xwayland server to open a window and uses the desktop audio server (PipeWire’s PulseAudio interface or PulseAudio) when available. It falls back to SDL2 with ALSA. Set `AUDIODEV` to select an audio device, for example `AUDIODEV=plughw:1,0`. This version targets Linux with X11 and uses software rendering.

```sh
readelf -l -d target/release/toview
```

The static binary has no `INTERP` program header or `NEEDED` entries. For paths that begin with a hyphen, use `toview -- -video.mp4`.

## Translations

The UI language is selected from `LC_ALL`, `LC_MESSAGES`, `LANG`, and the colon-separated `LANGUAGES` list, in that order. A locale must be installed and have a translation. If no candidate succeeds, the player uses Russian. Russian, English, and Kazakh catalogs are embedded in the executable. Short language names in `LANGUAGES` can select an installed catalog without a matching system locale.

For other languages, install a GNU gettext catalog as `/usr/local/share/locale/<locale>/LC_MESSAGES/toview.mo` or `/usr/share/locale/<locale>/LC_MESSAGES/toview.mo`. Regional catalogs are tried before the base language. Add translations by creating a UTF-8 `.po` file based on `locales/en/LC_MESSAGES/toview.po`, then compile it with `msgfmt --check --check-format -o toview.mo toview.po`. The `gettext` build package provides `msgfmt`; it is not required to run the player.
