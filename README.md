# waywall

waywall is a Wayland video wallpaper client primarily targeted at tiling compositors such as Hyprland, Niri and Sway, which support the wlr-layer-shell protocol. Other compositors, such as KDE Plasma, already provide better-integrated wallpaper options and are not the focus of this project.

<https://github.com/user-attachments/assets/99ecf992-db35-4fcb-811c-7cd1131fb6b8>

## Dependencies

Requires a Wayland compositor with GPU support. Only FFmpeg needs to be installed explicitly:

```bash
# Arch Linux
sudo pacman -S ffmpeg

# Ubuntu 24.04 / Debian Bookworm
sudo apt install ffmpeg

# Fedora
sudo dnf install ffmpeg
```

Build dependencies:

```bash
# Arch Linux
sudo pacman -S base-devel pkg-config ffmpeg

# Ubuntu / Debian
sudo apt install pkg-config build-essential libavformat-dev libavcodec-dev libavutil-dev

# Fedora
sudo dnf install gcc pkg-config ffmpeg-devel
```

## Compilation

```bash
git clone <repo>
cd waywall
cargo build --release
```

## Usage

```bash
# Basic
waywall /path/to/video.mp4

# Specify target fps, hardware-accelerated decoding via VA-API, and multiple outputs
waywall --fps 30 --hwdec vaapi -o eDP-1,DP-3 /path/to/video.mp4
```

### CLI Flags

| Flag | Values | Default | Notes |
|------|--------|---------|-------|
| `-h, --help`      |                           |                       | Shows help |
| `-o, --output`    | output name               | all outputs           | For example, in Hyprland, you can see the name of your outputs with `hyprctl monitors` |
| `--fps`           | target fps                | source frame rate     | Integer between FPS_MIN-FPS_MAX. `target_fps` can have a maximum value equal to the source frame rate |
| `--hwdec`         | `no` or `vaapi`           | `no`                  | Enables hardware-accelerated decoding. `vaapi` uses the DRM pipeline resolving the compositor render node via VA-API; `no` uses software decoding with EGL/GL rendering. Requires a VA-API capable FFmpeg/driver and `/dev/dri/renderD*` access |
| `--scale`         | `native`, `fit`, `fill`   | `native`              | Scaling policy for the VAAPI/DRM pipeline (`--hwdec vaapi` only). `native` keeps the source resolution, `fit` scales down to fit the output, `fill` scales down to cover it. Never upscales |
| `--occlusion`     | `on` or `off`             | `off`                 | Experimental. Pauses rendering while every selected output is occluded. Only available on Hyprland; enabling it on any other compositor makes waywall fail at startup.|
| `<video_path>`    | file path                 | required              | mp4 video path |

### Output occlusion detection (experimental)

`--occlusion on` asks the compositor for output lock/occlusion state and pauses rendering while every selected output is occluded. Rendering resumes automatically when an output becomes visible again.

> **Warning:** this feature is experimental and may have bugs. It is currently
> only available on Hyprland, where it requires access to the Hyprland IPC
> sockets. Enabling `--occlusion on` on any other compositor makes waywall fail
> at startup. It is disabled by default.

## Recommended video formats

For low CPU/GPU usage as wallpaper:

```bash
# Convert to H.264 optimized for loop
ffmpeg -i original.mp4 \
  -c:v libx264 -preset slow -crf 18 \
  -an \
  -movflags +faststart \
  -vf "scale=1920:1080:flags=lanczos" \
  wallpaper.mp4

# AV1 (better quality/size, requires modern GPU for hwdec)
ffmpeg -i original.mp4 \
  -c:v libaom-av1 -crf 30 -b:v 0 \
  -an \
  wallpaper.mp4
```

## Known limitations

- **Resize not implemented**: monitor resolution changes do not
  resize `wl_egl_window`.

- **4K at 60fps video performance via EGL/GL**: `--hwdec no` may cause
  indefinite frame drops due to GPU upload overhead. Whenever possible, use `--hwdec vaapi` to improve performance.

## Troubleshooting

### Video does not appear / black screen

```bash
# Check logs with debug
RUST_LOG=waywall=debug cargo run --release -- video.mp4 2>&1 | head -30
```

### Error "zwlr_layer_shell_v1 not available"

The compositor does not support layer-shell. Verify that `WAYLAND_DISPLAY` points to the correct socket:

```bash
echo $WAYLAND_DISPLAY
ls /run/user/$(id -u)/
```

## License
This project is licensed under the GPLv3 License. See the [LICENSE](./LICENSE) file for details.
