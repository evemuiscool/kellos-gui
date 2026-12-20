# kellos-gui

The GUI for [kellos](../kellos): a display server (compositor), its protocol, a
client library with the start of a widget toolkit, and apps. Not Wayland, not X: its own
small protocol. Runs on kellos and on Linux.

```
proto/       wire protocol: one SOCK_SEQPACKET message per request/event, pixels in memfds (SCM_RIGHTS)
gfx/         rectangles, a canvas, the Terminus 8x16 font
client/      what apps use: Connection, Window, events, clipboard; ui.rs: buttons, labels,
             text fields, LineEdit (cursor, selection)
compositor/  the display server: windows, decorations, focus, pointer, keyboard; the
             shell (top bar, dock, app library)
apps/demo/   the first app
apps/term/   terminal (kernel PTYs, xterm-ish VT, scrollback with wheel/Shift+PgUp/scrollbar,
             copy/paste)
apps/edit/   text editor: undo/redo, clipboard, find, go to line, mouse selection
apps/files/  file manager: sortable list, rename/delete/new folder, copy/move, opens files in edit
wayland/     wlbridge: a Wayland server whose toplevels become native windows (GTK apps, Firefox)
tools/       ppm2png.py (screenshots), build-kellos.sh (binaries for kellos),
             install-kellos.sh (put them on a kellos disk image),
             qemu-kellos.sh (boot kellos in QEMU and drive the GUI)
```

## Running

```sh
cargo build
# On the host desktop, in a window (development):
cargo run -p compositor --features host -- --backend host --size 1280x800 --exec target/debug/demo
# No screen at all, driven by a script, with screenshots:
cargo run -p compositor -- --backend headless --size 1024x640 --script tests/demo.script
python3 tools/ppm2png.py target/shot2.ppm shot2.png
# kellos or a Linux text console: Vulkan to the monitor if there is one, else /dev/fb0;
# /dev/input/event* for input
compositor --exec demo
compositor --mode 2560x1440 --scale 1 --exec demo   # pick the mode and the scale
compositor --vk-list                                # what Vulkan sees (changes nothing)
```

The Vulkan backend (`--backend vk`, tried first by the default `auto`) drives the
monitor through VK_KHR_display, with no window system, and composites on the GPU: each
window surface (decorations included), the background and the cursor live in their own
texture; only changed rectangles are uploaded, and every frame draws them as quads,
scaled by an integer with exact texel fetches. Moving windows or the cursor uploads
nothing. At 4K the desktop is 1920x1080 at scale 2. The Vulkan loader is opened at run
time, so the compositor is a dynamically linked glibc binary; `cargo test -p compositor`
checks on every Vulkan device the host has that the GPU draws what the CPU compositor
does (exactly, but for rounding where translucent shell layers are blended). The shell
(top bar, dock, app library) is drawn at the monitor's own resolution, so its text is
sharp at 4K. The shaders' SPIR-V is committed; `tools/build-shaders.sh` rebuilds it.

On kellos, in QEMU, fully automatic (installs to /disk/gui on a copy of its disk.img, types
the command into its shell, clicks the PS/2 mouse, saves target/qemu/shot*.png):

```sh
tools/qemu-kellos.sh            # kellos checked out at ../kellos
```

On kellos by hand: `tools/install-kellos.sh ../kellos/disk.img` builds the binaries
and puts them (and glibc, if missing) on the disk. For the Vulkan backend run kellos's
`tools/install-vulkan.sh` on it too. Then run `/disk/gui/compositor --exec /disk/gui/demo`.

Wayland apps run under `wlbridge`, which listens on `$XDG_RUNTIME_DIR/wayland-gui-0`
and starts its `--exec` program with `WAYLAND_DISPLAY` set:

```sh
cargo run -p compositor -- --backend headless --size 1280x800 --script tests/firefox.script
wlbridge --exec evince                 # on the compositor's desktop
wlbridge --exec tools/wl-firefox.sh    # Firefox with a throwaway profile
```

Each xdg_toplevel is a native window; its subsurfaces and popups (menus, dropdowns,
tooltips) are drawn into it, so popups stay inside their window. Text clipboard goes
both ways through the compositor's. `WLBRIDGE_DEBUG=1` logs every request and event.

Ctrl+Alt+Backspace quits the compositor. Alt+Tab cycles windows, Alt+F4 closes one.
Drag a window by its title bar (or Alt+drag anywhere in it); the X closes it. Resize by
dragging an edge or corner, or Alt+right drag. Maximise with the title bar's square
button, a double click on the title bar or Alt+F10; Alt+F11 is fullscreen (F11 in
Firefox works too).

## Status

- Compositing on the GPU (Vulkan, VK_KHR_display) or in software with damage
  tracking (fbdev, host window via winit + softbuffer, headless); evdev input ✅
- Runs on kellos (QEMU): fbdev, PS/2 mouse and keyboard through its evdev ✅
- Server-side decorations, focus, raise, move, close, implicit pointer grab ✅
- Keyboard: evdev codes + US-layout text and modifiers to the focused window ✅
- Runs on kellos on bare metal: fbdev ✅, Vulkan on the RTX 2080 Ti with GPU
  compositing ✅
- Interactive resizing (edges, corners, Alt+right drag; Configure, one in flight) ✅
- Maximise and fullscreen (also xdg_toplevel set_maximized/set_fullscreen) ✅
- Clipboard (text, any size, via memfd) ✅
- Terminal copy/paste: mouse selection (word/URL, line), Ctrl+Shift+C/V, middle
  button, wrapped lines joined, bracketed paste, OSC 52 ✅
- Shell: top bar, dock, app library with search, sharp at 4K ✅
- Wayland apps through wlbridge (wl_shm, subsurfaces, xdg-shell popups, seat,
  data device): GTK 3/4 apps and Firefox on the host ✅, on kellos ✅
- Popups outside their window, client-side decorations without the native frame ❌
- A fuller toolkit ❌

The fonts are Terminus (terminal and apps) and Noto Sans (the shell and title bars),
both under the SIL Open Font License (`gfx/font/OFL-Terminus.txt`,
`compositor/fonts/OFL-NotoSans.txt`).

## License

GPL-2.0-only (`LICENSE`), except the Terminus and Noto Sans fonts (SIL Open Font
License).
