# Screensaurus (MVP)

Screensaurus is a macOS-oriented remote-control prototype:

- Define one or more phone-style desktop frame regions (`full` or `keyboard_only`).
- Host an HTTP server your phone can open.
- Stream a live view of the selected frame.
- Send mouse and keyboard input from the phone back to your Mac.
- Switch between frames with buttons on the phone UI.

## Run

```bash
cargo run
```

Server listens on `http://0.0.0.0:7878`.

From your phone (same Wi-Fi), open:

- `http://<your-mac-ip>:7878`

You can get your local IP on macOS with:

```bash
ipconfig getifaddr en0
```

## macOS permissions

You may need to grant permissions to the terminal/app running this binary:

- **Screen Recording** (for live frame capture)
- **Accessibility** (for keyboard/mouse injection)
- **Command line tools** (`xcrun swiftc`) for building the ScreenCaptureKit dylib

## What is implemented now

- Frame registry API (`GET/POST/DELETE /api/frames`)
- Frame update API (`PATCH /api/frames/{id}` for move/scale)
- WebSocket stream endpoint (`GET /api/frame/{id}/stream.ws`)
- MJPEG stream endpoint (`GET /api/frame/{id}/stream.mjpg`, fallback/debug)
- JPEG capture endpoint per frame (`GET /api/frame/{id}/image.jpg`)
- Remote input endpoint (`POST /api/frame/{id}/input`)
- Automatic frame persistence to `frames.json` (loaded on startup, saved on frame changes)
- Native ScreenCaptureKit dylib pipeline (preferred for WS stream, with Rust fallback)
- Built-in mobile web client at `/` with:
  - low-latency live WebSocket stream to canvas (client-driven next-frame flow)
  - trackpad-style cursor movement (bounded to frame edges)
  - explicit left/right click controls
  - submit-based "insert text" input for typing on host
  - visible-frame move + scale controls for the selected frame
  - button-based frame switching
  - simplified control-only UI

## Current limitation

This MVP captures configured desktop regions but does **not yet draw native on-desktop phone overlays**.
Frame regions are currently managed through the web UI/API by coordinates.

## Suggested next step

Add a native transparent always-on-top macOS overlay window for draggable/resizable phone frames.
