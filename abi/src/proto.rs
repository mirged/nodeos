//! Wire protocols for the standard NodeOS services.
//!
//! A NodeOS "system call" for anything above the nine kernel primitives is a
//! message on a channel. That means the protocols *are* the operating system's
//! interface, and they belong in the ABI crate alongside the syscall numbers
//! rather than in whichever service happens to implement them today.
//!
//! Every protocol follows the same shape:
//!
//! * request kinds are `0xNNNN`, replies are the request kind with `0x8000`
//!   set, so a reply is always recognisable without tracking state;
//! * a failed reply sets [`crate::message::MessageFlags::ERROR`] and carries a
//!   little-endian `i32` status in the payload;
//! * capabilities travel in the message's handle array, never encoded in the
//!   payload -- there is no such thing as a "file descriptor number" that means
//!   something to another process.

/// Turn a request kind into its reply kind.
pub const fn reply_kind(request: u32) -> u32 {
    request | 0x8000
}

/// Encode an error status as a reply payload.
pub fn encode_error(status: crate::Error) -> [u8; 4] {
    (status.to_raw() as i32).to_le_bytes()
}

/// A protocol struct together with its wire bytes.
///
/// Every payload here is a `repr(C)` struct, and the obvious way to get its
/// bytes -- `slice::from_raw_parts` over a local -- is a trap. The slice
/// borrows a value the borrow checker cannot see, so nothing stops the
/// compiler reusing that local's stack slot the moment its last *tracked* use
/// goes by, and the caller sends whatever landed there instead. It is a trap
/// that springs quietly: the message is the right length and the right kind,
/// and only the numbers inside it are wrong.
///
/// Wrapping the value fixes it for the usual reason -- the byte slice borrows
/// `self`, whose lifetime the compiler does track:
///
/// ```ignore
/// let request = Encoded::new(WmCreateSurface { width, height, flags: 0, _reserved: 0 });
/// channel.call(Message::new(WM_CREATE_SURFACE).with_payload(request.bytes()))
/// ```
#[repr(transparent)]
pub struct Encoded<T: Copy> {
    value: T,
}

impl<T: Copy> Encoded<T> {
    /// Take ownership of a payload struct.
    pub const fn new(value: T) -> Self {
        Self { value }
    }

    /// The struct's bytes, borrowed from it.
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: `self.value` is owned by `self` and so outlives the returned
        // borrow, and `T` is one of this module's `repr(C)` plain-old-data
        // payload structs, every byte of which is initialised.
        unsafe { core::slice::from_raw_parts(&self.value as *const T as *const u8, core::mem::size_of::<T>()) }
    }
}

/// Read a `repr(C)` payload struct out of a message, if the payload is long
/// enough to hold one.
///
/// The inverse of [`Encoded`], and the reason every service used to carry its
/// own copy of this function.
pub fn decode<T: Copy>(payload: &[u8]) -> Option<T> {
    if payload.len() < core::mem::size_of::<T>() {
        return None;
    }
    // SAFETY: the length is checked above, and every payload struct in this
    // module is `repr(C)` plain-old-data with no invalid bit patterns. Read
    // unaligned because a payload is a byte buffer with no alignment promise.
    Some(unsafe { (payload.as_ptr() as *const T).read_unaligned() })
}

/// Decode an error status from a reply payload.
pub fn decode_error(payload: &[u8]) -> Option<crate::Error> {
    if payload.len() < 4 {
        return None;
    }
    let raw = i32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as i64;
    crate::Error::from_raw(raw)
}

// ---------------------------------------------------------------------------
// Launcher -> service
// ---------------------------------------------------------------------------

/// A launcher introducing a new client to a service. The client's server-side
/// channel endpoint travels in the handle array.
pub const CONNECT: u32 = 0x0101;

// ---------------------------------------------------------------------------
// Log service
// ---------------------------------------------------------------------------

/// Log a line. Payload: one severity byte followed by UTF-8 text.
pub const LOG_WRITE: u32 = 0x1001;
/// Ask the log service for its statistics.
pub const LOG_STATS: u32 = 0x1002;

/// Severity levels understood by the log service.
pub mod log_level {
    /// Something failed.
    pub const ERROR: u8 = 0;
    /// Something unexpected but handled.
    pub const WARN: u8 = 1;
    /// Normal progress.
    pub const INFO: u8 = 2;
    /// Detail.
    pub const DEBUG: u8 = 3;
}

// ---------------------------------------------------------------------------
// Service registry
// ---------------------------------------------------------------------------

/// Publish a service under a name. Handle array: the service's listening
/// endpoint.
pub const REGISTRY_PUBLISH: u32 = 0x2001;
/// Look up a service by name. Reply handle array: a fresh connection to it.
pub const REGISTRY_LOOKUP: u32 = 0x2002;
/// List the names visible to this client.
pub const REGISTRY_LIST: u32 = 0x2003;

// ---------------------------------------------------------------------------
// Filesystem
// ---------------------------------------------------------------------------

/// Create a file. Payload: path.
pub const FS_CREATE: u32 = 0x3001;
/// Open an existing node. Payload: path. Reply payload: [`FsOpenReply`].
pub const FS_OPEN: u32 = 0x3002;
/// Read from a node. Payload: [`FsReadRequest`]. Reply payload: the bytes.
pub const FS_READ: u32 = 0x3003;
/// Write to a node. Payload: [`FsWriteHeader`] followed by the bytes.
pub const FS_WRITE: u32 = 0x3004;
/// Stat a node. Payload: path. Reply payload: [`FsStat`].
pub const FS_STAT: u32 = 0x3005;
/// List a directory. Payload: path. Reply payload: NUL-separated names.
pub const FS_LIST: u32 = 0x3006;
/// Remove a node. Payload: path.
pub const FS_UNLINK: u32 = 0x3007;
/// Obtain a memory object for a file's contents, for zero-copy access.
/// Payload: path. Reply handle array: the memory object.
pub const FS_GET_VMO: u32 = 0x3008;
/// Create a directory. Payload: path.
pub const FS_MKDIR: u32 = 0x3009;
/// Report filesystem statistics.
pub const FS_STATFS: u32 = 0x300A;
/// Release a node identifier returned by [`FS_OPEN`]. Payload:
/// [`FsCloseRequest`].
///
/// A node identifier is not a capability -- it is an index into the service's
/// own table, meaningful only on the channel it was issued on -- so it needs
/// an explicit release. The alternative, a channel per open file, would make
/// closing automatic at the cost of one kernel object per file; see
/// `docs/FILESYSTEM.md`.
pub const FS_CLOSE: u32 = 0x300B;
/// Set a file's length, truncating or extending it. Payload:
/// [`FsTruncateRequest`].
pub const FS_TRUNCATE: u32 = 0x300C;
/// Move a node to a new path, replacing a file already there. Payload: the
/// old path, a NUL, the new path. Atomic where the volume supports it; a
/// volume that cannot rename answers `NotSupported`, and the client copies.
pub const FS_RENAME: u32 = 0x300D;
/// Make everything written so far durable before replying. Empty payload.
pub const FS_SYNC: u32 = 0x300E;
/// Make `path` a Unix-domain socket that connections reach. Payload: path.
/// Handle array: the listener's endpoint, on which each connection arrives
/// as an [`FS_SOCKET_CONNECTION`] message. The name lives in the service's
/// memory, not on the disk: it goes on `FS_UNLINK`, or when the service
/// restarts.
pub const FS_BIND: u32 = 0x300F;
/// Connect to the socket at `path`. Payload: path. Handle array: the
/// connecting side's other endpoint, which the service hands the listener.
/// Fails with `NotFound` for no socket there, `PeerClosed` for one nobody
/// listens on any more.
pub const FS_CONNECT: u32 = 0x3010;
/// Sent (not a request) to a listener: one connection. Handle array: its
/// endpoint.
pub const FS_SOCKET_CONNECTION: u32 = 0x3011;
/// Snapshots of the whole volume (NodeFS only; FAT answers `NotSupported`).
/// Payload: one [`fs_snapshot`] operation byte, then a name for every
/// operation but `LIST`. `LIST` replies with one line per snapshot, oldest
/// first: `name generation seconds-since-epoch` (0 when unknown).
/// `ROLLBACK` makes the named snapshot the live state, atomically; files
/// the client has open that the snapshot does not hold answer `NotFound`
/// from then on.
pub const FS_SNAPSHOT: u32 = 0x3012;

/// Operations of [`FS_SNAPSHOT`].
pub mod fs_snapshot {
    /// List the snapshots.
    pub const LIST: u8 = 0;
    /// Keep the volume as it is now, under a name.
    pub const CREATE: u8 = 1;
    /// Forget a snapshot.
    pub const DELETE: u8 = 2;
    /// Make a snapshot the live state again.
    pub const ROLLBACK: u8 = 3;
}

/// Node kinds.
pub mod fs_kind {
    /// A regular file.
    pub const FILE: u32 = 1;
    /// A directory.
    pub const DIRECTORY: u32 = 2;
    /// A Unix-domain socket ([`super::FS_BIND`]).
    pub const SOCKET: u32 = 3;
}

/// Reply to [`FS_OPEN`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FsOpenReply {
    /// Stable object identifier within the filesystem.
    pub node: u64,
    /// Size in bytes.
    pub size: u64,
    /// See [`fs_kind`].
    pub kind: u32,
    /// Padding.
    pub _reserved: u32,
}

/// Payload of [`FS_READ`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FsReadRequest {
    /// Node identifier from [`FS_OPEN`].
    pub node: u64,
    /// Byte offset.
    pub offset: u64,
    /// Bytes requested.
    pub length: u32,
    /// Padding.
    pub _reserved: u32,
}

/// Header of a [`FS_WRITE`] payload; the bytes to write follow it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FsWriteHeader {
    /// Node identifier from [`FS_OPEN`].
    pub node: u64,
    /// Byte offset.
    pub offset: u64,
    /// Bytes to write.
    pub length: u32,
    /// Padding.
    pub _reserved: u32,
}

/// Reply to [`FS_STAT`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FsStat {
    /// Stable object identifier.
    pub node: u64,
    /// Size in bytes.
    pub size: u64,
    /// Number of entries, for a directory.
    pub entries: u32,
    /// See [`fs_kind`].
    pub kind: u32,
    /// Creation time, nanoseconds since boot.
    pub created_ns: u64,
    /// Last modification time, nanoseconds since boot.
    pub modified_ns: u64,
}

/// Payload of [`FS_CLOSE`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FsCloseRequest {
    /// Node identifier from [`FS_OPEN`].
    pub node: u64,
}

/// Payload of [`FS_TRUNCATE`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FsTruncateRequest {
    /// Node identifier from [`FS_OPEN`].
    pub node: u64,
    /// The length the file should have afterwards.
    pub length: u64,
}

/// Reply to [`FS_STATFS`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FsStatFs {
    /// Nodes currently open on this connection.
    pub nodes: u64,
    /// Bytes the volume holds in total.
    pub bytes: u64,
    /// Bytes not yet allocated to any file.
    pub free: u64,
    /// Block-device requests served since boot.
    pub requests: u64,
    /// Bytes in one allocation unit.
    pub block_size: u64,
    /// Filesystem type, as an eight-byte NUL-padded tag ("FAT16", "FAT32", "NODEFS").
    pub kind: u64,
}

// ---------------------------------------------------------------------------
// Console
// ---------------------------------------------------------------------------

/// Report the console's geometry. No payload. Reply payload: [`ConsoleInfo`].
pub const CONSOLE_GET_INFO: u32 = 0x5001;
/// Clear the screen and reset the cursor to the origin. No payload.
pub const CONSOLE_CLEAR: u32 = 0x5002;
/// Write text at the cursor, wrapping and scrolling like a TTY. Payload:
/// UTF-8 bytes.
pub const CONSOLE_WRITE_TEXT: u32 = 0x5003;
/// Move the text cursor. Payload: [`ConsoleCursor`].
pub const CONSOLE_SET_CURSOR: u32 = 0x5004;
/// Fill a rectangle of pixels. Payload: [`ConsoleFillRect`].
pub const CONSOLE_FILL_RECT: u32 = 0x5005;
/// Draw a one-pixel-wide line. Payload: [`ConsoleDrawLine`].
pub const CONSOLE_DRAW_LINE: u32 = 0x5006;
/// Read one line of input, sent with `channel_call`. The console holds the
/// reply until Enter is pressed, echoing keystrokes to the display itself as
/// they arrive. No request payload. Reply payload: the UTF-8 line, without
/// the trailing newline.
pub const CONSOLE_READ_LINE: u32 = 0x5007;
/// Read one raw key press, sent with `channel_call`. The console holds the
/// reply until the next key is pressed, and does *not* echo it or edit a line:
/// the client is doing its own editing. Key releases are not reported. This is
/// what a shell or a full-screen text program reads to build a line editor
/// with history and cursor movement. No request payload. Reply payload:
/// [`ConsoleKey`].
pub const CONSOLE_READ_KEY: u32 = 0x5008;
/// Report the cursor's cell. No payload. Reply payload: [`ConsoleCursor`].
/// A client that redraws a line needs to know where the console last put the
/// cursor, which only the console tracks.
pub const CONSOLE_GET_CURSOR: u32 = 0x5009;
/// Set terminal text size. Payload: little-endian u32 (0 small, 1 normal,
/// 2 large). Earlier output is rewrapped; reply payload is [`ConsoleInfo`].
pub const CONSOLE_SET_FONT: u32 = 0x500A;
/// Write text to the error stream: [`CONSOLE_WRITE_TEXT`] for a program's
/// standard error. The console shows it like any other text; a process
/// serving another program's console (a parent that redirected its output)
/// can send it somewhere else. A server that does not know it replies with
/// an error, and the writer falls back to [`CONSOLE_WRITE_TEXT`].
pub const CONSOLE_WRITE_ERROR: u32 = 0x500B;
/// [`CONSOLE_READ_KEY`] without waiting: the next queued key press, or an
/// error reply carrying `ShouldWait` when there is none. What a program
/// polling its keyboard with a timeout asks (ncurses' `getch` with a delay).
pub const CONSOLE_TRY_READ_KEY: u32 = 0x500C;
/// Which of a program's standard streams are the terminal. No payload.
/// Reply payload: three bytes, for input, output and error, each 1 when that
/// stream is the console itself and 0 when whoever serves the channel sends
/// it somewhere else (a file, a pipe). The console answers all ones; a
/// process serving another's console (`program > file`, a pipe) answers for
/// what it does with each stream, so that `isatty` tells the truth.
pub const CONSOLE_STREAMS: u32 = 0x500D;
/// The signal bit (the first user bit) the console raises on its client's
/// end of the channel when Ctrl+C is pressed and nobody is reading raw keys:
/// whoever runs the foreground program interrupts it.
pub const CONSOLE_INTERRUPT_SIGNAL: u32 = 1 << 24;

/// Reply to [`CONSOLE_GET_INFO`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ConsoleInfo {
    /// Framebuffer width, in pixels.
    pub width_px: u32,
    /// Framebuffer height, in pixels.
    pub height_px: u32,
    /// Text columns in the padded terminal viewport.
    pub cols: u32,
    /// Text rows in the padded terminal viewport.
    pub rows: u32,
}

/// Payload of [`CONSOLE_SET_CURSOR`], and the reply to [`CONSOLE_GET_CURSOR`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ConsoleCursor {
    /// Column, in glyph cells.
    pub col: u32,
    /// Row, in glyph cells.
    pub row: u32,
}

/// Reply to [`CONSOLE_READ_KEY`].
///
/// The same fields the compositor's `WmEvent` carries for a key, minus the
/// surface and geometry: a key press, decoded once in the compositor.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ConsoleKey {
    /// PS/2 set 1 make code, without the release bit.
    pub scancode: u8,
    /// 1 when the code arrived `0xE0`-prefixed.
    pub extended: u8,
    /// Always 1 today; releases are not reported.
    pub pressed: u8,
    /// Decoded character, or 0 for a key with no printable form.
    pub ascii: u8,
    /// See [`wm_mod`].
    pub modifiers: u32,
    /// Padding.
    pub _reserved: u32,
}

/// A packed 0xRRGGBB colour, as used by [`ConsoleFillRect`] and
/// [`ConsoleDrawLine`]. The console's framebuffer may use a different pixel
/// layout; converting is the console service's job, not the protocol's.
pub type Rgb = u32;

/// Payload of [`CONSOLE_FILL_RECT`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ConsoleFillRect {
    /// Left edge, in pixels.
    pub x: u32,
    /// Top edge, in pixels.
    pub y: u32,
    /// Width, in pixels.
    pub w: u32,
    /// Height, in pixels.
    pub h: u32,
    /// Fill colour.
    pub color: Rgb,
}

/// Payload of [`CONSOLE_DRAW_LINE`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ConsoleDrawLine {
    /// Start X, in pixels.
    pub x0: u32,
    /// Start Y, in pixels.
    pub y0: u32,
    /// End X, in pixels.
    pub x1: u32,
    /// End Y, in pixels.
    pub y1: u32,
    /// Line colour.
    pub color: Rgb,
}

// ---------------------------------------------------------------------------
// Window system
// ---------------------------------------------------------------------------
//
// The compositor owns the one framebuffer and the one keyboard. A client owns
// a *surface*: a memory object of its own pixels, which it draws into at its
// own pace and then commits. The compositor decides where -- and whether --
// those pixels appear on the screen, and which client the next keystroke
// belongs to.
//
// Nothing here mentions the framebuffer's geometry, its address, or the
// keyboard. That is the point: a client holding a compositor channel holds
// authority over its own window and nothing else, which is strictly less than
// the `Display`/`Input` device capabilities it would otherwise need.

/// Create a surface. Payload: [`WmCreateSurface`], optionally followed by the
/// window title as UTF-8. Reply payload: [`WmSurfaceInfo`]; reply handle
/// array: the surface's memory object, which the client maps shared.
pub const WM_CREATE_SURFACE: u32 = 0x6001;
/// Publish a damaged region of a surface. Payload: [`WmDamage`]. The reply is
/// the compositor's acknowledgement that it has finished reading those pixels,
/// which is also what paces a client that draws faster than the screen.
pub const WM_COMMIT: u32 = 0x6002;
/// Rename a window. Payload: [`WmSurfaceRef`] followed by the title as UTF-8.
pub const WM_SET_TITLE: u32 = 0x6003;
/// Destroy a surface and its window. Payload: [`WmSurfaceRef`].
pub const WM_DESTROY_SURFACE: u32 = 0x6004;

/// An input or lifecycle event, sent by the compositor to a client without
/// being asked. Payload: [`WmEvent`].
///
/// Sent non-blocking and dropped if the client's queue is full: a client that
/// has stopped reading its events must not be able to stall the compositor,
/// and therefore everyone else's window with it.
pub const WM_EVENT: u32 = 0x6010;

/// Event kinds carried in [`WmEvent::kind`].
pub mod wm_event {
    /// A key was pressed or released. See [`super::WmEvent`]'s key fields.
    pub const KEY: u32 = 1;
    /// This surface now has the keyboard focus.
    pub const FOCUS_IN: u32 = 2;
    /// This surface no longer has the keyboard focus.
    pub const FOCUS_OUT: u32 = 3;
    /// The compositor is asking the client to exit.
    pub const CLOSE: u32 = 4;
    /// The window's content area changed size; `width`/`height` are the new
    /// dimensions and the surface memory object has been replaced.
    pub const CONFIGURE: u32 = 5;
    /// The pointer moved while it was over this surface, or while this
    /// surface held the implicit grab of a button press. `x`/`y` are the
    /// pointer's position relative to the surface's content origin, and
    /// `buttons` is the mask of buttons held down -- a client that drags
    /// wants both in one event, not a motion event and a separate query.
    pub const POINTER_MOTION: u32 = 6;
    /// A pointer button changed state over this surface. `button` names the
    /// button, `pressed` says which way, and `x`/`y`/`buttons` carry the same
    /// meaning as for [`POINTER_MOTION`].
    pub const POINTER_BUTTON: u32 = 7;
}

/// Pointer buttons, as the bits of [`super::WmEvent::buttons`].
///
/// Bit values rather than indices: the state of every button at once is what
/// a client that is dragging something needs, and one field carrying all of
/// them costs no more than one carrying a single button. The button named by
/// [`super::WmEvent::button`] on a [`wm_event::POINTER_BUTTON`] event is
/// exactly one of these bits.
pub mod wm_button {
    /// The primary button.
    pub const LEFT: u32 = 1 << 0;
    /// The secondary button.
    pub const RIGHT: u32 = 1 << 1;
    /// The middle button.
    pub const MIDDLE: u32 = 1 << 2;
}

/// Modifier bits carried in [`WmEvent::modifiers`].
pub mod wm_mod {
    /// Either shift key is down.
    pub const SHIFT: u32 = 1 << 0;
    /// Either control key is down.
    pub const CTRL: u32 = 1 << 1;
    /// Either alt key is down.
    pub const ALT: u32 = 1 << 2;
    /// The Meta/Windows key used for compositor shortcuts.
    pub const META: u32 = 1 << 3;
}

/// Payload of [`WM_CREATE_SURFACE`]. The title, if any, follows these bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmCreateSurface {
    /// Desired content width in pixels. The compositor may grant less; the
    /// reply says what was actually allocated.
    pub width: u32,
    /// Desired content height in pixels.
    pub height: u32,
    /// Reserved for surface options; must be zero.
    pub flags: u32,
    /// Padding.
    pub _reserved: u32,
}

/// Reply to [`WM_CREATE_SURFACE`]. The surface's memory object travels in the
/// reply's handle array.
///
/// The buffer is `pitch * height` bytes of 32bpp `0x00RRGGBB` pixels -- the
/// same format as the framebuffer, so the compositor's blit is a copy.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmSurfaceInfo {
    /// Identifier for this surface, unique within the connection. Used by
    /// every later request and by every event about this window.
    pub surface: u32,
    /// Content width in pixels.
    pub width: u32,
    /// Content height in pixels.
    pub height: u32,
    /// Bytes per scanline.
    pub pitch: u32,
    /// Size of the memory object, in bytes.
    pub size: u64,
}

/// Payload of [`WM_COMMIT`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmDamage {
    /// Surface identifier from [`WmSurfaceInfo`].
    pub surface: u32,
    /// Left edge of the damaged region, in surface pixels.
    pub x: u32,
    /// Top edge of the damaged region, in surface pixels.
    pub y: u32,
    /// Width of the damaged region.
    pub w: u32,
    /// Height of the damaged region.
    pub h: u32,
    /// Padding.
    pub _reserved: u32,
}

/// Payload of the requests that only name a surface.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmSurfaceRef {
    /// Surface identifier from [`WmSurfaceInfo`].
    pub surface: u32,
    /// Padding.
    pub _reserved: u32,
}

/// Payload of [`WM_EVENT`].
///
/// A key event carries both the decoded character and the raw PS/2 set 1
/// scancode that produced it. Decoding once, in the compositor, is what stops
/// every client from needing a keymap; keeping the raw code is what lets a
/// client with its own keymap -- Doom, whose key handling predates this
/// protocol by thirty years -- keep using it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmEvent {
    /// Surface the event is about.
    pub surface: u32,
    /// See [`wm_event`].
    pub kind: u32,
    /// PS/2 set 1 make code, without the release bit.
    pub scancode: u8,
    /// 1 when the code arrived `0xE0`-prefixed.
    pub extended: u8,
    /// 1 for a press, 0 for a release.
    pub pressed: u8,
    /// Decoded character, or 0 for a key with no printable form.
    pub ascii: u8,
    /// See [`wm_mod`].
    pub modifiers: u32,
    /// New content width, for [`wm_event::CONFIGURE`].
    pub width: u32,
    /// New content height, for [`wm_event::CONFIGURE`].
    pub height: u32,
    /// Pointer X relative to the surface's content origin, for
    /// [`wm_event::POINTER_MOTION`] and [`wm_event::POINTER_BUTTON`].
    ///
    /// Signed, and deliberately not clamped to the surface: a client holding
    /// an implicit grab keeps receiving motion after the pointer has left its
    /// window, and a value that wrapped at the edge would turn a drag off the
    /// top-left corner into a jump across the window.
    pub x: i32,
    /// Pointer Y. See [`WmEvent::x`].
    pub y: i32,
    /// Buttons held down, as [`wm_button`] bits, for the pointer events.
    pub buttons: u32,
    /// The button whose state changed, for [`wm_event::POINTER_BUTTON`]: one
    /// [`wm_button`] bit. Zero for every other event.
    pub button: u32,
}

// ---------------------------------------------------------------------------
// Window management
// ---------------------------------------------------------------------------
//
// With no window manager the display shows one surface at a time, full
// screen (the console, or the program in front). A client that sends
// [`WM_MANAGE`] becomes the window manager, and the display turns into a
// compositor that does what it is told:
//
// * every other client's surface is a *window* that starts unmapped; the
//   manager hears of it as a [`wm_notify::MAP_REQUEST`] and decides where it
//   goes, how big it is, whether it is shown, and what is above what;
// * the display paints the windows in stacking order with the border the
//   manager gave each, over a background colour, and draws the pointer;
// * keys go to the window with the focus, except the chords the manager
//   grabbed; buttons go to the window under the pointer, except the ones the
//   manager grabbed, and the manager hears of every press so it can focus on
//   click.
//
// This is the division X11 makes between a server and a window manager, kept
// to what a tiling desktop needs. The manager's own surfaces (a bar, a menu)
// are windows too, unmapped until it maps them, and never reported back to
// it. Surface identifiers are unique across the whole display while a
// manager runs, so one number names a window in every message. When the
// manager's connection closes, every window goes back to full screen.
//
// Requests other than [`WM_MANAGE`] and [`WM_QUERY_POINTER`] are one-way:
// send them without waiting, and the display applies them in order.

/// Become the window manager. Payload: none. Reply payload: [`WmScreen`].
/// Fails with `AlreadyExists` while another client manages the display.
pub const WM_MANAGE: u32 = 0x6020;
/// Place, resize, restack and border a window. Payload: [`WmConfigure`].
///
/// A size change replaces the window's memory object: the owner receives a
/// [`wm_event::CONFIGURE`] carrying the new one (with the old pixels copied
/// into its top-left corner, so nothing flashes before it redraws).
pub const WM_WINDOW_CONFIGURE: u32 = 0x6021;
/// Show or hide a window. Payload: [`WmWindowRef`], `value` 1 to show.
pub const WM_WINDOW_MAP: u32 = 0x6022;
/// Give a window the keyboard focus, or nobody (`window` 0). Payload:
/// [`WmWindowRef`].
pub const WM_WINDOW_FOCUS: u32 = 0x6023;
/// Ask a window's owner to close it ([`wm_event::CLOSE`]). Payload:
/// [`WmWindowRef`]. The shell console's window, the session, refuses this
/// and [`WM_WINDOW_KILL`] with `AccessDenied`.
pub const WM_WINDOW_CLOSE: u32 = 0x6024;
/// Disconnect a window's owner from the display, taking all its windows with
/// it. Payload: [`WmWindowRef`].
pub const WM_WINDOW_KILL: u32 = 0x6025;
/// Add or remove a grab. Payload: [`WmGrab`].
pub const WM_GRAB: u32 = 0x6026;
/// Move the pointer. Payload: [`WmPoint`].
pub const WM_WARP_POINTER: u32 = 0x6027;
/// Where the pointer is. Payload: none. Reply payload: [`WmPointerInfo`].
pub const WM_QUERY_POINTER: u32 = 0x6028;
/// The colour behind the windows. Payload: [`WmWindowRef`], `value` the
/// `0x00RRGGBB` colour (`window` ignored).
pub const WM_SET_BACKGROUND: u32 = 0x6029;

/// Something the window manager should know, sent by the display without
/// being asked. Payload: [`WmNotify`], followed by a window title for
/// [`wm_notify::MAP_REQUEST`] and [`wm_notify::TITLE`].
pub const WM_NOTIFY: u32 = 0x6030;

/// Kinds of [`WmNotify`].
pub mod wm_notify {
    /// A client created a window and wants it shown. `w`/`h` are the size
    /// it asked for, `client` says whose it is.
    pub const MAP_REQUEST: u32 = 1;
    /// A window is gone: destroyed, or its owner disconnected.
    pub const DESTROY: u32 = 2;
    /// A window's title changed; the new one follows the payload.
    pub const TITLE: u32 = 3;
    /// A grabbed key changed state. `detail` is the Linux key code
    /// ([`super::evdev_key`]), `pressed` which way, `mods` the modifiers.
    pub const KEY: u32 = 4;
    /// A pointer button changed state. `detail` is the X-style button number
    /// (1 left, 2 middle, 3 right, 4/5 wheel). `window` is the window under
    /// the pointer (0: the background), `x`/`y` relative to its content,
    /// `root_x`/`root_y` on the screen. With [`super::wm_notify_flags::OBSERVED`]
    /// set the press also went to the window: the manager is only being told.
    pub const BUTTON: u32 = 5;
    /// The pointer moved while the manager held the pointer grab or a
    /// grabbed button.
    pub const MOTION: u32 = 6;
    /// The pointer moved onto `window` (0: the background).
    pub const ENTER: u32 = 7;
}

/// Bits of [`WmNotify::flags`].
pub mod wm_notify_flags {
    /// The event also went to the window; see [`super::wm_notify::BUTTON`].
    pub const OBSERVED: u32 = 1 << 0;
}

/// Kinds of [`WmGrab`].
pub mod wm_grab {
    /// One chord: `mods` plus the Linux key code `code`. Reported as
    /// [`super::wm_notify::KEY`] instead of reaching the focused window.
    pub const KEY: u32 = 1;
    /// One chord: `mods` plus the X-style button number `code`, anywhere on
    /// the screen. Reported as [`super::wm_notify::BUTTON`], and the drag that
    /// follows as [`super::wm_notify::MOTION`] until the button is released.
    pub const BUTTON: u32 = 2;
    /// Every key, for as long as the grab is held (a menu).
    pub const KEYBOARD: u32 = 3;
    /// Every pointer event, for as long as the grab is held (a drag).
    pub const POINTER: u32 = 4;
    /// Report every button press on a window as an observed
    /// [`super::wm_notify::BUTTON`] (click to focus). `code`/`mods` unused.
    pub const OBSERVE_CLICKS: u32 = 5;
}

/// Bits of [`WmConfigure::mask`]: which fields to apply.
pub mod wm_configure {
    /// Apply `x`.
    pub const X: u32 = 1 << 0;
    /// Apply `y`.
    pub const Y: u32 = 1 << 1;
    /// Apply `width`.
    pub const WIDTH: u32 = 1 << 2;
    /// Apply `height`.
    pub const HEIGHT: u32 = 1 << 3;
    /// Apply `border_width`.
    pub const BORDER_WIDTH: u32 = 1 << 4;
    /// Apply `border_color`.
    pub const BORDER_COLOR: u32 = 1 << 5;
    /// Put the window above every other.
    pub const RAISE: u32 = 1 << 6;
    /// Put the window below every other.
    pub const LOWER: u32 = 1 << 7;
}

/// Reply to [`WM_MANAGE`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmScreen {
    /// Screen width in pixels.
    pub width: u32,
    /// Screen height in pixels.
    pub height: u32,
}

/// Payload of [`WM_WINDOW_CONFIGURE`]. `x`/`y` are where the window's outer
/// edge (its border) goes; `width`/`height` are its content.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmConfigure {
    /// The window.
    pub window: u32,
    /// See [`wm_configure`].
    pub mask: u32,
    /// Left edge of the border, on the screen.
    pub x: i32,
    /// Top edge of the border, on the screen.
    pub y: i32,
    /// Content width in pixels.
    pub width: u32,
    /// Content height in pixels.
    pub height: u32,
    /// Border thickness in pixels.
    pub border_width: u32,
    /// Border colour, `0x00RRGGBB`.
    pub border_color: u32,
}

/// Names a window, with one value whose meaning the request gives.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmWindowRef {
    /// The window.
    pub window: u32,
    /// What the request says it means.
    pub value: u32,
}

/// Payload of [`WM_GRAB`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmGrab {
    /// See [`wm_grab`].
    pub kind: u32,
    /// 1 to take the grab, 0 to release it. For [`wm_grab::KEY`] and
    /// [`wm_grab::BUTTON`], 2 releases every grab of that kind.
    pub take: u32,
    /// [`wm_mod`] bits.
    pub mods: u32,
    /// Key code or button number.
    pub code: u32,
}

/// Payload of [`WM_WARP_POINTER`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmPoint {
    /// Screen X.
    pub x: i32,
    /// Screen Y.
    pub y: i32,
}

/// Reply to [`WM_QUERY_POINTER`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmPointerInfo {
    /// Screen X.
    pub x: i32,
    /// Screen Y.
    pub y: i32,
    /// [`wm_button`] bits.
    pub buttons: u32,
    /// The window under the pointer, 0 for none.
    pub window: u32,
    /// [`wm_mod`] bits.
    pub mods: u32,
    /// Padding.
    pub _reserved: u32,
}

/// Payload of [`WM_NOTIFY`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WmNotify {
    /// See [`wm_notify`].
    pub kind: u32,
    /// The window it is about.
    pub window: u32,
    /// The connection the window belongs to, for [`wm_notify::MAP_REQUEST`].
    pub client: u32,
    /// See [`wm_notify_flags`].
    pub flags: u32,
    /// Pointer X relative to the window's content.
    pub x: i32,
    /// Pointer Y relative to the window's content.
    pub y: i32,
    /// Width, for [`wm_notify::MAP_REQUEST`].
    pub w: u32,
    /// Height, for [`wm_notify::MAP_REQUEST`].
    pub h: u32,
    /// Pointer X on the screen.
    pub root_x: i32,
    /// Pointer Y on the screen.
    pub root_y: i32,
    /// [`wm_mod`] bits.
    pub mods: u32,
    /// [`wm_button`] bits held down.
    pub buttons: u32,
    /// Key code or button number.
    pub detail: u32,
    /// 1 for a press, 0 for a release.
    pub pressed: u32,
}

/// A PS/2 set 1 make code as a Linux key code: what `wl_keyboard.key`
/// carries, and what X key codes are minus 8. Unprefixed codes up to F12 are
/// the same numbers; `0xE0`-prefixed ones need the table. 0: no such key.
pub fn evdev_key(scancode: u8, extended: bool) -> u32 {
    if !extended {
        return match scancode {
            0x01..=0x58 => scancode as u32,
            _ => 0,
        };
    }
    match scancode {
        0x1C => 96,  // KP Enter
        0x1D => 97,  // Right Ctrl
        0x35 => 98,  // KP /
        0x37 => 99,  // Print Screen
        0x38 => 100, // Right Alt
        0x47 => 102, // Home
        0x48 => 103, // Up
        0x49 => 104, // Page Up
        0x4B => 105, // Left
        0x4D => 106, // Right
        0x4F => 107, // End
        0x50 => 108, // Down
        0x51 => 109, // Page Down
        0x52 => 110, // Insert
        0x53 => 111, // Delete
        0x5B => 125, // Left Meta
        0x5C => 126, // Right Meta
        0x5D => 127, // Menu
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Audio
// ---------------------------------------------------------------------------

/// Ask the audio service what it can play. Reply payload: [`AudioInfo`].
pub const AUDIO_GET_INFO: u32 = 0x7001;
/// Start a sound on one voice. Payload: [`AudioPlay`] followed by the samples.
///
/// A voice that is already playing is *replaced*, not layered: that is what a
/// game's sound channel means, and doing it here rather than making the client
/// stop and start is one round trip instead of two.
pub const AUDIO_PLAY: u32 = 0x7002;
/// Silence one voice. Payload: [`AudioVoice`].
pub const AUDIO_STOP: u32 = 0x7003;
/// Change a voice's volume and stereo position mid-sound, or the master
/// volume. Payload: [`AudioVolume`].
pub const AUDIO_SET_VOLUME: u32 = 0x7004;
/// Ask whether a voice is still sounding. Payload: [`AudioVoice`].
/// Reply payload: [`AudioVoiceState`].
pub const AUDIO_QUERY_VOICE: u32 = 0x7005;
/// Append samples to a streaming voice. Payload: [`AudioPlay`] followed by
/// the samples, exactly as for [`AUDIO_PLAY`].
///
/// Where [`AUDIO_PLAY`] replaces a voice, this extends it: if the voice is
/// still sounding at the same rate and format, the samples are played straight
/// after the ones already queued, with no gap and no restart. If it is silent
/// -- never started, stopped, or run dry -- this starts it, so a client that
/// falls behind recovers by simply carrying on. A long sound (a video's
/// soundtrack, music) is fed this way in chunks a message can carry, and
/// [`AUDIO_QUERY_VOICE`]'s `remaining` says how far ahead of the card the
/// client is, which is also the clock a player synchronises its pictures to.
pub const AUDIO_QUEUE: u32 = 0x7006;

/// Sample formats [`AUDIO_PLAY`] accepts.
///
/// Both are mono, because both callers are: a mixer that is given stereo
/// material has nothing left to do with a stereo position.
pub mod audio_format {
    /// Unsigned 8-bit mono -- the format Doom's DMX sound lumps are in, and
    /// the reason it is here rather than a conversion in every client.
    pub const U8: u32 = 1;
    /// Signed 16-bit little-endian mono.
    pub const S16: u32 = 2;
}

/// Flags for [`AudioPlay`].
pub mod audio_flags {
    /// Repeat until stopped.
    pub const LOOP: u32 = 1 << 0;
}

/// The voice number meaning "the mix as a whole" in [`AudioVolume`].
pub const AUDIO_MASTER_VOICE: u32 = u32::MAX;

/// Reply to [`AUDIO_GET_INFO`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioInfo {
    /// Sample rate the hardware is running at, in hertz. A client does not
    /// have to match it -- [`AudioPlay::rate`] says what its samples are and
    /// the service resamples -- but a client that can choose should choose
    /// this.
    pub sample_rate: u32,
    /// Channels the hardware is playing (2 for the AC'97 driver).
    pub channels: u32,
    /// Bits per hardware sample.
    pub bits: u32,
    /// How many voices can sound at once.
    pub voices: u32,
    /// Milliseconds of audio buffered ahead of the play position. This is the
    /// latency between [`AUDIO_PLAY`] and the first sample leaving the card,
    /// and a client that wants to feel responsive should know it.
    pub latency_ms: u32,
    /// Padding.
    pub _reserved: u32,
}

/// Header of an [`AUDIO_PLAY`] payload; the samples follow it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioPlay {
    /// Which voice to sound this on, `0..AudioInfo::voices`.
    pub voice: u32,
    /// Sample rate of the attached samples, in hertz.
    pub rate: u32,
    /// See [`audio_format`].
    pub format: u32,
    /// See [`audio_flags`].
    pub flags: u32,
    /// Loudness, 0 (silent) to 255 (full).
    pub volume: u32,
    /// Stereo position: 0 hard left, 128 centre, 255 hard right.
    pub separation: u32,
}

/// Names one voice, for [`AUDIO_STOP`] and [`AUDIO_QUERY_VOICE`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioVoice {
    /// Voice number.
    pub voice: u32,
    /// Padding.
    pub _reserved: u32,
}

/// Payload of [`AUDIO_SET_VOLUME`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioVolume {
    /// Voice number, or [`AUDIO_MASTER_VOICE`].
    pub voice: u32,
    /// Loudness, 0 to 255.
    pub volume: u32,
    /// Stereo position, 0 to 255. Ignored for the master.
    pub separation: u32,
    /// Padding.
    pub _reserved: u32,
}

/// Reply to [`AUDIO_QUERY_VOICE`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioVoiceState {
    /// 1 while the voice still has samples to play.
    pub playing: u32,
    /// Samples remaining, in the client's own rate.
    pub remaining: u32,
}
