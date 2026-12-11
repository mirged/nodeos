# mlcde: the NodeOS desktop

[mlcde](https://github.com/mirged/mlcde) is a Lua-scriptable desktop for X11
written in Rust: a window manager with a bar, a run launcher, menus, classic
tiling workspaces and "tectonic" mode, one endless desk you pan a camera across.
On NodeOS it is the window manager of the display broker. It is the same
program, built with its `nodeos` feature, with the same configuration, the same
Lua API and the same key bindings.

**Status:** mlcde starts from the shell, takes over the display and places,
borders, focuses and closes windows. The console and Doom tile side by side,
and the run launcher (Super+p) lists and starts NodeOS programs.
`make test-desktop` checks this. The gaps are in §5.

## 1. Running it

```sh
make mlcde                     # once: builds build/lx/mlcde.nxf and copies the fonts
make                           # puts both on the disk
make run
```

At the shell:

```text
/home > mlcde &
[1] mlcde
/home > doom &
```

`&` starts a program without the shell waiting for it ([CONSOLE.md](CONSOLE.md)).
mlcde takes over the display and the console becomes a window. Doom opens beside
it. Super is the mod key: Super+p is the run launcher, Super+Shift+q closes the
focused window, Super+h/j/k/l pans the camera and Super+arrows move focus.
Super+/ lists every binding. Scroll Lock works as Super too, which helps when the host keeps
the Super key for itself. When mlcde exits, the display goes back to one
full-screen window at a time.

The configuration is mlcde's own: `~/.config/mlcde/init.lua`, that is
`/home/.config/mlcde/init.lua`. Without one, the built-in default is used.
mlcde's log and its saved desk are kept in `/state/mlcde`.

`scripts/build-mlcde.sh` clones mlcde's `nodeos` branch into `build/cache`.
`MLCDE_SRC=/path/to/mlcde make mlcde` builds a local checkout instead, and
`MLCDE_REV` picks another branch or commit.

## 2. How it fits

```text
  console     doom      video ...        ordinary display clients: WM_CREATE_SURFACE,
     |          |         |              WM_COMMIT, WM_EVENT, as before
     +----------+---------+
                |
            display  ---- shadow frame, borders, pointer ----> framebuffer
                |
     WM_MANAGE, WM_WINDOW_*, WM_GRAB ...  |  WM_NOTIFY
                |
              mlcde  (liblx: musl + Rust std; nodeos/x11rb in place of x11rb)
```

**The display** (`user/display`) has two modes. With no window manager it
behaves as it always has: one full-screen window at a time, and Meta cycles
through them. Once a client sends `WM_MANAGE`, it becomes an X-like server for
that one client (`user/display/src/manage.rs`):

- new windows are created unmapped, at the size they asked for, and announced
  to the manager with a `MAP_REQUEST` notification;
- the manager places, sizes, stacks, borders, maps and focuses them
  (`WM_WINDOW_CONFIGURE`, `_MAP`, `_FOCUS`). A resize gives the client a new
  memory object through the `CONFIGURE` event that console, doom and video
  already handled;
- the display composites every mapped window into a shadow frame (a memory
  object; the display's heap is 4 MiB), copies the changed rectangle to the
  framebuffer and draws the pointer on top;
- keys go to the focused window unless the manager grabbed the chord or the
  whole keyboard. Pointer buttons work the same way, with implicit grabs and
  enter notifications. `OBSERVE_CLICKS` lets the manager see clicks that went
  to a window, which mlcde uses for click-to-focus;
- `WM_WINDOW_CLOSE` asks a window's owner to close it, and `WM_WINDOW_KILL`
  disconnects the owner. The console's window refuses both: it is the session,
  and nothing restarts it.

When the manager disconnects, every window goes back to full screen. The
protocol is in `abi/src/proto.rs`, in the "Window management" section.

**liblx** gives a Linux program that knows it is on NodeOS a narrow way to reach
NodeOS itself (`user/lx/src/native.rs`). `__nodeos_display` takes the display
channel the program was started with, which turns off liblx's own Wayland
compositor. `__nodeos_handle_fd` makes a descriptor that `poll` reports readable
when a handle is. `__nodeos_send`, `_call`, `_receive`, `_map`, `_unmap` and
`_close` work on handles the program already holds. None of them grants new
authority. Programs that mlcde starts inherit the display, as they would from
the shell.

**mlcde** keeps its X11 code. Its `nodeos` feature swaps the `x11rb` crate for
`nodeos/x11rb` in the mlcde tree, which has the same API and answers the
requests mlcde makes from display messages. Atoms and properties live in the
shim. Window titles become `WM_NAME`/`_NET_WM_NAME`. mlcde's own windows (bar,
menus, launcher) are display surfaces with mapped pixels, so `put_image` writes
them and commits the damage. X keycodes are Linux key codes + 8, with a US
keymap. The modules that need X extensions (the GL compositor, RandR monitors,
XInput devices, screenshots, live thumbnails, the settings window) have NodeOS
stand-ins in `src/nodeos/`. Each reports "not available on NodeOS" instead of
failing.

## 3. Building

`scripts/build-mlcde.sh` runs `scripts/lx-cargo build --release
--no-default-features --features nodeos`. The release build is unstripped and
uses `panic = "abort"`, so the raw-syscall check can name functions and no
unwinder is needed. The script then packs `build/lx/mlcde.nxf` with 512 MiB of
address space and copies DejaVu Sans and DejaVu Sans Mono from the host into
`build/fonts`. NodeOS has no fontconfig, so mlcde resolves `sans` and
`monospace` to those files in `/system/packages/mlcde/fonts`. Other names are
tried as file names there.

The X11 build is unchanged: `cargo build` in mlcde still builds the X11 desktop,
and the two features exclude each other.

## 4. Testing

`make test-desktop` boots a copy of the disk and runs these checks:
- `mlcde &` starts mlcde, and it becomes the window manager;
- the shell still answers in its retiled window;
- `doom &` is placed beside it;
- the launcher starts `sysinfo`;
- Super+Shift+q closes Doom;
- a second close is refused by the console.

Screenshots are saved to `build/desktop-*.ppm`. `make test-shell` covers the
display without a manager.

## 5. Not done yet

| Gap | What it needs |
| --- | --- |
| **No terminal for Super+Return.** The default binding looks for alacritty, kitty, ... and finds none. | A terminal program: the console as a launchable program with its own shell, or a terminal emulator in libdraw. |
| **`mlcde msg` / `mlcde eval` cannot reach the session.** liblx has no `AF_UNIX` sockets, so mlcde logs one warning and runs without its command socket. | Unix-domain sockets in liblx, or IPC over a NodeOS channel. |
| **mlcde's warnings print into the console.** A background program's stderr is the shell's console. | A log level for NodeOS, or stderr for background jobs going to a file. |
| **Slow turns.** Opening the launcher scans `/system/commands` (about 1 s), and starting a program blocks mlcde while the NXF loads. | Caching the program list. An asynchronous spawn in liblx. |
| No screenshots, live thumbnails in the zoom view, monitor configuration, input device settings or settings window. | Reading back the screen through the display; one stand-in each in mlcde's `src/nodeos/`. |
| The keymap is US only. | Layouts in `nodeos/x11rb/src/keymap.rs`. |
| No scroll wheel or key repeat in windows. | The same work as HOI4.md M4. |

Two problems turned up while testing this. Neither comes from the port:

- With `-smp 2`, `libnode::clock_ns()` can go backwards between CPUs. Doom
  computes `clock_ns() - started` and panics on the underflow.
- In `make test-lua`, `stdtest`'s `Condvar::wait_timeout` reports a wake instead
  of a timeout. It does the same with master's liblx.
