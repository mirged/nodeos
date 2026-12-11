# Console and shell

The boot path is `display -> console -> shell`. `display` owns the framebuffer
and PS/2 keyboard. It grants full-screen shared-memory surfaces to console and
explicitly launched applications. It contains no layout, window decoration,
desktop, taskbar or launcher UI. It also owns the PS/2 mouse, whose motion
and buttons go to the full-screen surface in front (a Linux program's
Wayland pointer, through liblx); the console itself ignores the mouse. The `WM_*` names in the wire ABI
are retained for existing applications; they now describe full-screen surfaces.

Only the active surface's damage is copied to the framebuffer. Commits from
inactive clients are acknowledged without touching the display. When a client
exits, its surfaces are dropped and the previous full-screen session is restored.
Input is polled before frame messages, preventing a fast rendering client from
starving the keyboard. Meta+Q asks an application to close; the base console is
protected from that shortcut. Meta/Scroll Lock cycles sessions.

`libnode::session::launch` reads NXF data directly into a VMO in 32 KiB chunks
and introduces a private display endpoint for each child. The shell waits on
`PROCESS_TERMINATED`, giving foreground apps exclusive use of the console input
path and preventing overlapping prompts. Process exit status is not currently
exposed by the ABI; this is completion waiting, not POSIX job control.

The text grid stores visible cells and at most 512 history rows, including their
colours. An underline cursor is restored before each edit and repainted after it.
Shift+Page Up/Down changes only the viewport, preserving the live insertion
point. New text returns to live output. Clear resets text, history and cursor.

The line editor tracks its origin as text wraps and the terminal scrolls.
History recalls erase any old suffix. Ctrl+A/E/U/K/W/C/L, Delete and the usual
navigation keys are interpreted in the shell, with Control checked as a modifier
rather than assuming control bytes arrive from the keyboard. Completion includes
the commands along `PATH` (`/system/commands`), in addition to builtins and filesystem paths.
Input is capped at 2048 characters and history at 128 adjacent-distinct entries.

The parser first validates the whole input. Single quotes are literal; double
quotes accept escaped characters plus \n and \t; unquoted backslash escapes one
character. Newlines and semicolons separate commands, and comments start only
at word boundaries. Unfinished quotes/escapes and unsupported operators fail
before any commands execute. Command files are UTF-8, at most 64 KiB and eight
levels deep. A command ending in `&` (`mlcde &`) starts without the shell
waiting for it; the shell numbers it as a job and says `[n] done` at the next
prompt after it exits. A background program cannot be part of a pipeline or
be redirected. There is no job control beyond that (no `fg`, `bg` or `jobs`).

`cp` validates source and destination before truncation, refuses self-copies,
and requires `-f` for replacement. It copies in 32 KiB chunks and checks short
writes. Copy failures retain the source; a destination created during a failed
copy can contain a partial result. `grep` scans chunks and keeps line fragments
across reads; one line is bounded to 32 KiB. `more` also streams chunks and
counts both wraps and newlines before pausing for input.

Checks: `make test-shell`, `make test-shell-parser`, `make test-fat-read` and
`make test-terminal`. The QEMU workflow test uses an isolated disk and validates
saved bytes on the host (scripts/disk) after the guest shuts down.

## Readability and text size

The terminal uses checked-in grayscale glyph atlases derived from DejaVu Sans
Mono, with its redistribution license in `user/libdraw/src/terminal-font/`.
The normal size uses 16-pixel glyphs in 10x22 cells, small uses 13-pixel glyphs
in 8x18 cells, and large uses 20-pixel glyphs in 13x26 cells. A 16-pixel inset
keeps text off the framebuffer edges. The original 8x8 font remains available
for existing apps; the shell console uses the new font independently.

`font small|normal|large` sends `CONSOLE_SET_FONT` and receives updated console
geometry. Existing coloured cells are retained and wrapped to the new column
count, with the oldest history trimmed at the existing bound. The line editor
reads geometry again before each command. Text size changes last for the current
console session. Atlas regeneration uses `scripts/build-terminal-font.py` and
system FreeType; ordinary builds need neither host fonts nor FreeType.

The text grid is a small VT100/xterm-style terminal, described exactly by
the `nodeos` terminfo entry (`tools/terminfo/nodeos.ti`; the shell sets
`TERM=nodeos`): cursor addressing and motion, erase in line and display,
insert and delete of characters and lines, a scrolling region, the
alternate screen (`?1049`), cursor visibility, saved cursor, SGR colours
(16, 256 and direct RGB; bold, dim, reverse) and the DEC line-drawing set.
Box-drawing and block characters are painted as rectangles, since the font
is ASCII; other non-ASCII characters show as `?`. A newline also returns
the carriage, so terminfo's `cud1` and `ind` are escape sequences, and the
late wrap (`xenl`) applies in the alternate screen, where full-screen
programs draw. Incomplete sequences are retained across IPC writes and
occupy no text cells. Unknown sequences are ignored, and queries (device
attributes, cursor reports) get no answer. `CONSOLE_TRY_READ_KEY` lets a
program poll the keyboard (ncurses' timed `getch`), and `CONSOLE_STREAMS`
tells a program which of its streams are the terminal, so that a relay
feeding a pipe makes `isatty` false.
A Linux program can also open a pseudo-terminal (`/dev/ptmx`, in liblx,
`docs/MUSL.md`). A program `execve`d with a pty as its stdio is given a
console channel like any other, served by its relay from the pty
(`user/lx/src/relay.rs`): `CONSOLE_GET_INFO` reports the pty's window size,
and key reads come from what the master side wrote. This is how a tmux pane
works, with tmux itself drawing on the real console.
Scrolling moves only the text viewport, preserving the inset margins. Cursor
and damage rectangles use the active font's cell metrics throughout.

Help groups related commands and accepts individual command names. File argument
counts are checked before execution, and common errors use plain-language text.
Directory listings put folders first and show sizes in B/KiB/MiB. A second Tab
lists ambiguous completions without discarding the line being edited. Directory
completion adds `/`, and Ctrl+Left/Right and Ctrl+D support word movement and
forward deletion.
