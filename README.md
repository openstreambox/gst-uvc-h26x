<!--
SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
SPDX-License-Identifier: LGPL-2.1-or-later
-->

# gst-uvc-h26x

`libuvcsrc` is a GStreamer source for UVC cameras that output H.264 or H.265.
It's written in Rust using gstreamer-rs and libusb.

**Experimental.** H.265, PTZ controls and recovery through USB hubs still
need testing with physical cameras.

## Build

On Debian trixie, use rustup for a recent Rust toolchain (tested with
Rust 1.100.0). Install the build dependencies and GStreamer tools with apt.

    sudo apt install build-essential pkg-config libgstreamer1.0-dev \
      libgstreamer-plugins-base1.0-dev libusb-1.0-0-dev gstreamer1.0-tools

Build the plugin and check that GStreamer can load it.

    cargo build --release --locked
    export GST_PLUGIN_PATH="$PWD/target/release"
    gst-inspect-1.0 libuvcsrc

The tests use a mock camera and require no USB access.

    cargo test --locked -- --test-threads=4

### Debian packages

Use Docker to build packages for arm64 and amd64 and check the amd64
package in a clean Debian trixie container.

    packaging/build-debs.sh 2026.12.0-beta.1 "$PWD/target/deb" "$PWD/target/deb-cache"
    packaging/load-check.sh amd64 "$PWD/target/deb" 2026.12.0-beta.1

Installing the package replaces any existing installation of
`gstreamer1.0-libuvcsrc` or `gstreamer1.0-libuvch264src`.

## Use

You need write access to the camera's device node under `/dev/bus/usb/`.
While streaming, the plugin detaches the `uvcvideo` driver. The camera's
`/dev/video*` nodes are unavailable until the stream stops.

Record H.264 from the first camera at 1920×1080.

    gst-launch-1.0 -e libuvcsrc index=0 ! video/x-h264,width=1920,height=1080 ! \
      h264parse ! matroskamux ! filesink location=camera.mkv

For H.265, use `video/x-h265` and `h265parse`. On Debian, both parsers are in
`gstreamer1.0-plugins-bad` and `matroskamux` is in `gstreamer1.0-plugins-good`.

By default, the source selects the largest frame size the pipeline accepts,
then the highest available frame rate at that size. To request a specific
rate, add `framerate=30000/1001` or another fraction to the caps.

`libuvch26xsrc` and `libuvch264src` are aliases for `libuvcsrc`. The source
outputs a byte stream with one access unit per buffer.

### Properties

| Property | Meaning |
|---|---|
| `index` | Camera number (default `0`), `serial:<serial>`, hexadecimal `<vendor>:<product>` or `bus:<bus>:<address>` |
| `pan`, `tilt`, `zoom` | Absolute positions on cameras that support them |
| `control-socket`, `control-socket-path` | Enable the Unix control socket and optionally set its path |
| `auto-port-reset` | Reset the USB port when the stream stalls (on by default) |
| `reconnect` | Off by default. When enabled, reopens the camera on a stall and skips port resets |
| `deep-port-recovery` | If streaming does not resume after a reset, reauthorize the camera or cycle its port (off by default, requires sysfs write access) |
| `reset-rearm-frames` | Output buffers required before another reset or deep recovery (default `30`) |
| `max-payload`, `transfer-buffers` | USB payload size and number of transfers in flight (`0` for automatic) |
| `deliverable-caps` | Modes offered by the open camera (read-only) |

On Linux, `iso-batch-ms` targets 1–16 ms per High Speed or SuperSpeed
isochronous transfer (`bInterval=1`). Shorter batches reduce buffering.
Longer ones can save CPU.
The default (`0`) selects up to 12 ms. To keep delivery even, it uses 10 ms
instead of 12 ms when only 10 ms divides the frame interval exactly, as at
25 fps. An explicit `transfer-buffers` count (clamped to 2–100) takes
priority and limits automatic batches to 32 packets.
Explicit durations are capped at half a frame and shortened to fit the
frame size and 3200 queued packets. On failure the source retries at the
original size (up to 32 packets). Changes apply on the next start or
reconnect. For example, `libuvcsrc iso-batch-ms=10 transfer-buffers=12`
requests a 120 ms queue. Shorter queues can stop sooner but tolerate
less scheduling delay.

Run `gst-inspect-1.0 libuvcsrc` for the full property list and the
`set-ptz` and `filter-deliverable-caps` action signals.

The control socket accepts `PAN_TILT <pan> <tilt>`, `ZOOM <zoom>`,
`GET_POSITION` and `GET_CAPABILITIES`. Send one command per connection, with
decimal numbers and single spaces. A line end is optional. The reply to
anything else starts with `ERROR:`. Use a unique socket path per instance
if you set it manually.

The source caches codec parameter sets by camera selector, codec and frame
size in `$XDG_CACHE_HOME/gstreamer1.0-libuvcsrc`, usually
`~/.cache/gstreamer1.0-libuvcsrc`. Use `index=serial:<serial>` if camera
order can vary. Delete the directory to clear the cache. A service without a
home directory needs `XDG_CACHE_HOME`, otherwise nothing is cached.

Older versions used `~/.spspps`. You can delete that directory. The first
start after the update takes the parameter sets from the camera again.

## Known limits

- Camera control requests can block indefinitely if the camera stops responding.
- If another process reuses the control socket path during shutdown, the
  plugin may remove that socket.
- For USB ID `2ca3:0023`, the plugin excludes modes above the pixel rate of
  3840×2160 at 30 fps.

## Licence

[LGPL-2.1-or-later](LICENSE). See [packaging/copyright](packaging/copyright)
for third-party notices.
