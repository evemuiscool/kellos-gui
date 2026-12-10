# rust-os-gui

The GUI for [rust-os](../rust-os): a display server (compositor), its protocol, a
client library with the start of a widget toolkit, and apps. Not Wayland, not X: its own
small protocol. Runs on rust-os and on Linux.

```
proto/       wire protocol: one SOCK_SEQPACKET message per request/event, pixels in memfds (SCM_RIGHTS)
gfx/         rectangles, a canvas, the Terminus 8x16 font
client/      what apps use: Connection, Window, events; ui.rs: buttons, labels, text fields
compositor/  the display server: windows, decorations, focus, pointer, keyboard
apps/demo/   the first app
tools/       ppm2png.py (screenshots), build-rustos.sh (static binaries for rust-os),
             qemu-rustos.sh (boot rust-os in QEMU and drive the GUI)
```

## Running

```sh
cargo build
# On the host desktop, in a window (development):
cargo run -p compositor --features host -- --backend host --size 1280x800 --exec target/debug/demo
# No screen at all, driven by a script, with screenshots:
cargo run -p compositor -- --backend headless --size 1024x640 --script tests/demo.script
python3 tools/ppm2png.py target/shot2.ppm shot2.png
# A Linux text console or rust-os: /dev/fb0 + /dev/input/event*
compositor --exec demo
```

On rust-os, in QEMU, fully automatic (installs to /disk/gui on a copy of its disk.img, types
the command into its shell, clicks the PS/2 mouse, saves target/qemu/shot*.png):

```sh
tools/qemu-rustos.sh            # rust-os checked out at ../rust-os
```

On rust-os by hand: `tools/build-rustos.sh` makes static binaries in target/rustos/bin;
put them on its disk and run `/disk/gui/compositor --exec /disk/gui/demo`.

Ctrl+Alt+Backspace quits the compositor. Alt+Tab cycles windows, Alt+F4 closes one.
Drag a window by its title bar; the X closes it.

## Status

- Software compositing with damage tracking; backends: fbdev + evdev, host window
  (winit + softbuffer), headless ✅
- Runs on rust-os (QEMU): fbdev, PS/2 mouse and keyboard through its evdev ✅
- Server-side decorations, focus, raise, move, close, implicit pointer grab ✅
- Keyboard: evdev codes + US-layout text and modifiers to the focused window ✅
- Vulkan backend for the RTX 2080 Ti (VK_KHR_display) ❌
- Resizing, a fuller toolkit, a terminal (rust-os needs PTYs first) ❌

The font is Terminus (SIL Open Font License, `gfx/font/OFL-Terminus.txt`).
