//! Text terminal state: visible cells, a cursor and bounded scrollback.
//!
//! The grid is also a small VT100/xterm-style terminal, enough for programs
//! that draw the whole screen through terminfo (ncurses, tmux): absolute
//! cursor addressing, erase and insert/delete of characters and lines, a
//! scrolling region, an alternate screen, SGR colours (16, 256 and direct),
//! and the DEC line-drawing set. The terminfo entry that describes exactly
//! this is `tools/terminfo/nodeos.ti`.
use crate::terminal_font::{TerminalFont, MARGIN};
use crate::{Canvas, Rgb};
use alloc::{collections::VecDeque, vec, vec::Vec};

/// One cell. `byte` is a printable ASCII character, or one of the drawn
/// glyphs at [`GLYPH_LINES`] and up: the font has ASCII only, so box drawing
/// and blocks are painted as rectangles.
#[derive(Clone, Copy, PartialEq)]
struct Cell {
    byte: u8,
    fg: Rgb,
    bg: Rgb,
}

/// `0x80 | arms`: a line glyph whose arms (up 1, down 2, left 4, right 8)
/// reach from the cell's centre to its edges.
const GLYPH_LINES: u8 = 0x80;
const UP: u8 = 1;
const DOWN: u8 = 2;
const LEFT: u8 = 4;
const RIGHT: u8 = 8;
/// A full block, then the upper and lower halves, then three shades.
const GLYPH_FULL: u8 = 0x90;
const GLYPH_UPPER: u8 = 0x91;
const GLYPH_LOWER: u8 = 0x92;
const GLYPH_SHADE: u8 = 0x93; // light, medium, dark: 0x93..=0x95

/// Graphic rendition: what `SGR` sets.
#[derive(Clone, Copy, Default, PartialEq)]
struct Attrs {
    fg: Option<Rgb>,
    bg: Option<Rgb>,
    /// Which of the 16 colours `fg` is, so bold can brighten it.
    fg_index: Option<u8>,
    bold: bool,
    dim: bool,
    reverse: bool,
    hidden: bool,
}

/// The main screen while the alternate one is shown.
struct Saved {
    cells: Vec<Cell>,
    col: u32,
    row: u32,
}

/// What `ESC 7` / `CSI s` keep.
#[derive(Clone, Copy, Default)]
struct Cursor {
    col: u32,
    row: u32,
    attrs: Attrs,
    g0_graphics: bool,
}

const NORMAL: [Rgb; 8] = [
    0x101216, 0xFFA4A4, 0xA9D39A, 0xE9CF8D, 0x86BFFF, 0xCCA8F5, 0x8BD9DD, 0xE3E8EE,
];
const BRIGHT: [Rgb; 8] = [
    0x5C6370, 0xFFC4C4, 0xC6F0B6, 0xFFE8A8, 0xB0D6FF, 0xE2C8FF, 0xB0F0F2, 0xFFFFFF,
];

/// The xterm 256-colour palette.
fn palette(index: u8) -> Rgb {
    match index {
        0..=7 => NORMAL[index as usize],
        8..=15 => BRIGHT[index as usize - 8],
        16..=231 => {
            let i = index - 16;
            let level = |v: u8| -> u32 { if v == 0 { 0 } else { 55 + v as u32 * 40 } };
            (level(i / 36) << 16) | (level(i / 6 % 6) << 8) | level(i % 6)
        }
        _ => {
            let v = 8 + (index - 232) as u32 * 10;
            (v << 16) | (v << 8) | v
        }
    }
}

/// A terminal grid with 512 lines of scrollback and a visible underline cursor.
pub struct TextGrid {
    cols: u32,
    rows: u32,
    col: u32,
    row: u32,
    background: Rgb,
    foreground: Rgb,
    cells: Vec<Cell>,
    history: VecDeque<Vec<Cell>>,
    view: usize,
    font: TerminalFont,
    ink: Rgb,
    paper: Rgb,
    attrs: Attrs,
    // The escape parser: 0 text, 1 after ESC, 2 in a CSI, 3 in an OSC/DCS
    // string, 4 ESC inside that string, 5 a charset designation's final
    // byte, 6 another ESC sequence's final byte.
    escape: u8,
    params: [u16; 16],
    param_at: usize,
    private: u8,
    charset_slot: u8,
    utf8: u32,
    utf8_left: u8,
    // Scrolling region, inclusive.
    top: u32,
    bottom: u32,
    saved_cursor: Cursor,
    alt: Option<Saved>,
    cursor_visible: bool,
    autowrap: bool,
    /// The last column was written in the alternate screen: the next
    /// character wraps first (`xenl`).
    pending_wrap: bool,
    g0_graphics: bool,
    g1_graphics: bool,
    shift_out: bool,
    dirty: Option<(u32, u32)>,
}
impl TextGrid {
    /// Create a grid sized to the canvas.
    pub fn new(canvas: &Canvas, foreground: Rgb, background: Rgb) -> Self {
        let font = TerminalFont::Normal;
        let (cols, rows) = font.geometry(canvas);
        Self {
            cols,
            rows,
            col: 0,
            row: 0,
            background,
            foreground,
            cells: vec![
                Cell {
                    byte: b' ',
                    fg: foreground,
                    bg: background
                };
                (cols * rows) as usize
            ],
            history: VecDeque::new(),
            view: 0,
            font,
            ink: foreground,
            paper: background,
            attrs: Attrs::default(),
            escape: 0,
            params: [0; 16],
            param_at: 0,
            private: 0,
            charset_slot: 0,
            utf8: 0,
            utf8_left: 0,
            top: 0,
            bottom: rows.saturating_sub(1),
            saved_cursor: Cursor::default(),
            alt: None,
            cursor_visible: true,
            autowrap: true,
            pending_wrap: false,
            g0_graphics: false,
            g1_graphics: false,
            shift_out: false,
            dirty: None,
        }
    }
    /// Resize while preserving the overlap and clamping the cursor.
    pub fn resize(&mut self, canvas: &Canvas) {
        let (cols, rows) = self.font.geometry(canvas);
        let mut cells = vec![self.blank(); (cols * rows) as usize];
        for y in 0..rows.min(self.rows) {
            for x in 0..cols.min(self.cols) {
                cells[(y * cols + x) as usize] = self.cells[(y * self.cols + x) as usize];
            }
        }
        self.cols = cols;
        self.rows = rows;
        self.cells = cells;
        self.col = self.col.min(cols.saturating_sub(1));
        self.row = self.row.min(rows.saturating_sub(1));
        self.view = 0;
        self.top = 0;
        self.bottom = rows.saturating_sub(1);
        self.alt = None;
        self.pending_wrap = false;
        self.mark_all();
    }
    /// Pixel bounds of a terminal cell, including line spacing.
    pub fn cell_rect(&self, col: u32, row: u32) -> (u32, u32, u32, u32) {
        let (w, h) = self.font.metrics();
        (MARGIN + col * w, MARGIN + row * h, w, h)
    }
    /// The rows drawn since the last call, inclusive, if any.
    pub fn take_dirty(&mut self) -> Option<(u32, u32)> {
        self.dirty.take()
    }
    fn mark(&mut self, row: u32) {
        self.mark_rows(row, row);
    }
    fn mark_rows(&mut self, first: u32, last: u32) {
        self.dirty = Some(match self.dirty {
            None => (first, last),
            Some((a, b)) => (a.min(first), b.max(last)),
        });
    }
    fn mark_all(&mut self) {
        self.mark_rows(0, self.rows.saturating_sub(1));
    }
    /// Change text size, retaining and rewrapping earlier output and its colours.
    pub fn set_font(&mut self, canvas: &mut Canvas, font: TerminalFont) -> bool {
        let (cols, rows) = font.geometry(canvas);
        if cols == 0 || rows == 0 {
            return false;
        }
        if font == self.font {
            return true;
        }
        // A full-screen program owns the alternate screen's layout; the
        // rewrap below is for the main screen's lines of output.
        if self.alt.is_some() {
            self.leave_alt(canvas);
        }
        let old_col = self.col;
        let mut old = core::mem::take(&mut self.history);
        for line in self
            .cells
            .chunks(self.cols.max(1) as usize)
            .take(self.row as usize + 1)
        {
            old.push_back(line.to_vec());
        }
        let mut wrapped = VecDeque::new();
        for line in old {
            let end = line
                .iter()
                .rposition(|cell| cell.byte != b' ')
                .map(|i| i + 1)
                .unwrap_or(0);
            if end == 0 {
                wrapped.push_back(vec![self.blank(); cols as usize]);
            } else {
                for part in line[..end].chunks(cols as usize) {
                    let mut row = vec![self.blank(); cols as usize];
                    row[..part.len()].copy_from_slice(part);
                    wrapped.push_back(row);
                }
            }
            while wrapped.len() > 512 + rows as usize {
                wrapped.pop_front();
            }
        }
        let visible = wrapped.len().min(rows as usize);
        let split = wrapped.len() - visible;
        self.cells = vec![self.blank(); (cols * rows) as usize];
        for y in 0..visible {
            let row = wrapped.remove(split).unwrap();
            self.cells[y * cols as usize..(y + 1) * cols as usize].copy_from_slice(&row);
        }
        self.font = font;
        self.cols = cols;
        self.rows = rows;
        self.history = wrapped;
        self.col = old_col.min(cols - 1);
        self.row = visible.saturating_sub(1) as u32;
        self.view = 0;
        self.top = 0;
        self.bottom = rows - 1;
        self.pending_wrap = false;
        canvas.clear(self.background);
        self.redraw(canvas);
        true
    }
    /// The ink and paper the current rendition paints with.
    fn apply_attrs(&mut self) {
        let a = self.attrs;
        let mut fg = match (a.fg, a.fg_index) {
            (Some(_), Some(i)) if a.bold && i < 8 => BRIGHT[i as usize],
            (Some(fg), _) => fg,
            (None, _) if a.bold => 0xFFFFFF,
            (None, _) if a.dim => 0xA7B2BE,
            (None, _) => self.foreground,
        };
        let mut bg = a.bg.unwrap_or(self.background);
        if a.reverse {
            core::mem::swap(&mut fg, &mut bg);
        }
        if a.hidden {
            fg = bg;
        }
        self.ink = fg;
        self.paper = bg;
    }
    fn sgr(&mut self) {
        let mut index = 0;
        while index <= self.param_at {
            let p = self.params[index];
            match p {
                0 => self.attrs = Attrs::default(),
                1 => self.attrs.bold = true,
                2 => self.attrs.dim = true,
                7 => self.attrs.reverse = true,
                8 => self.attrs.hidden = true,
                22 => {
                    self.attrs.bold = false;
                    self.attrs.dim = false;
                }
                27 => self.attrs.reverse = false,
                28 => self.attrs.hidden = false,
                30..=37 => {
                    self.attrs.fg = Some(NORMAL[(p - 30) as usize]);
                    self.attrs.fg_index = Some((p - 30) as u8);
                }
                90..=97 => {
                    self.attrs.fg = Some(BRIGHT[(p - 90) as usize]);
                    self.attrs.fg_index = Some((p - 90 + 8) as u8);
                }
                39 => {
                    self.attrs.fg = None;
                    self.attrs.fg_index = None;
                }
                40..=47 => self.attrs.bg = Some(NORMAL[(p - 40) as usize]),
                100..=107 => self.attrs.bg = Some(BRIGHT[(p - 100) as usize]),
                49 => self.attrs.bg = None,
                38 | 48 => {
                    // 38;5;n and 38;2;r;g;b (and the same for 48).
                    let colour = match self.params.get(index + 1) {
                        Some(5) if index + 2 <= self.param_at => {
                            let n = self.params[index + 2].min(255) as u8;
                            index += 2;
                            Some((palette(n), (n < 16).then_some(n)))
                        }
                        Some(2) if index + 4 <= self.param_at => {
                            let c = |v: u16| v.min(255) as u32;
                            let rgb = (c(self.params[index + 2]) << 16)
                                | (c(self.params[index + 3]) << 8)
                                | c(self.params[index + 4]);
                            index += 4;
                            Some((rgb, None))
                        }
                        _ => None,
                    };
                    if let Some((rgb, n)) = colour {
                        if p == 38 {
                            self.attrs.fg = Some(rgb);
                            self.attrs.fg_index = n;
                        } else {
                            self.attrs.bg = Some(rgb);
                        }
                    }
                }
                _ => {}
            }
            index += 1;
        }
        self.apply_attrs();
    }
    fn param(&self, index: usize, default: u16) -> u32 {
        if index > self.param_at || self.params[index] == 0 {
            default as u32
        } else {
            self.params[index] as u32
        }
    }
    /// A blank in the current background: what erasing leaves (`bce`).
    fn erased(&self) -> Cell {
        Cell {
            byte: b' ',
            fg: self.ink,
            bg: self.paper,
        }
    }
    /// Erase columns `from..to` of a row.
    fn erase_cells(&mut self, canvas: &mut Canvas, row: u32, from: u32, to: u32) {
        let blank = self.erased();
        for col in from..to.min(self.cols) {
            self.put(canvas, col, row, blank);
        }
    }
    fn put(&mut self, canvas: &mut Canvas, col: u32, row: u32, cell: Cell) {
        let index = (row * self.cols + col) as usize;
        if index >= self.cells.len() {
            return;
        }
        self.cells[index] = cell;
        if self.view == 0 {
            self.draw_cell(canvas, col, row, cell);
        }
        self.mark(row);
    }
    fn draw_cell(&self, canvas: &mut Canvas, col: u32, row: u32, cell: Cell) {
        if cell.byte < 0x80 {
            self.font.draw(canvas, col, row, cell.byte, cell.fg, cell.bg);
            return;
        }
        let (x, y, w, h) = self.cell_rect(col, row);
        canvas.fill_rect(x, y, w, h, cell.bg);
        match cell.byte {
            GLYPH_FULL => canvas.fill_rect(x, y, w, h, cell.fg),
            GLYPH_UPPER => canvas.fill_rect(x, y, w, h / 2, cell.fg),
            GLYPH_LOWER => canvas.fill_rect(x, y + h / 2, w, h - h / 2, cell.fg),
            GLYPH_SHADE..=0x95 => {
                // A checker of 1, 2 or 3 pixels in 4.
                let level = (cell.byte - GLYPH_SHADE + 1) as u32;
                for dy in 0..h {
                    for dx in 0..w {
                        let on = match level {
                            1 => (dx % 2 == 0) && (dy % 2 == 0),
                            2 => (dx + dy) % 2 == 0,
                            _ => !((dx % 2 == 0) && (dy % 2 == 0)),
                        };
                        if on {
                            canvas.put_pixel(x + dx, y + dy, cell.fg);
                        }
                    }
                }
            }
            arms if arms & 0xF0 == GLYPH_LINES => {
                let (cx, cy) = (x + w / 2, y + h / 2);
                if arms & UP != 0 {
                    canvas.fill_rect(cx, y, 1, cy - y + 1, cell.fg);
                }
                if arms & DOWN != 0 {
                    canvas.fill_rect(cx, cy, 1, y + h - cy, cell.fg);
                }
                if arms & LEFT != 0 {
                    canvas.fill_rect(x, cy, cx - x + 1, 1, cell.fg);
                }
                if arms & RIGHT != 0 {
                    canvas.fill_rect(cx, cy, x + w - cx, 1, cell.fg);
                }
            }
            _ => {}
        }
    }
    /// Redraw rows `first..=last` from the cells.
    fn redraw_rows(&mut self, canvas: &mut Canvas, first: u32, last: u32) {
        if self.view == 0 {
            for row in first..=last.min(self.rows.saturating_sub(1)) {
                for col in 0..self.cols {
                    let cell = self.cells[(row * self.cols + col) as usize];
                    self.draw_cell(canvas, col, row, cell);
                }
            }
        }
        self.mark_rows(first, last);
    }
    /// Scroll rows `top..=bottom` up by `n`, blank rows entering at the bottom.
    /// Lines leaving the whole main screen go to the scrollback.
    fn scroll_up(&mut self, canvas: &mut Canvas, top: u32, bottom: u32, n: u32) {
        if top > bottom || bottom >= self.rows {
            return;
        }
        let height = bottom - top + 1;
        let n = n.min(height);
        let w = self.cols as usize;
        if top == 0 && bottom + 1 == self.rows && self.alt.is_none() {
            for k in 0..n as usize {
                if self.history.len() >= 512 {
                    self.history.pop_front();
                }
                self.history.push_back(self.cells[k * w..(k + 1) * w].to_vec());
            }
        }
        let blank = self.erased();
        let region = &mut self.cells[top as usize * w..(bottom as usize + 1) * w];
        region.rotate_left(n as usize * w);
        let start = region.len() - n as usize * w;
        region[start..].fill(blank);
        if self.view == 0 {
            let (cw, ch) = self.font.metrics();
            let (_, y, _, _) = self.cell_rect(0, top);
            canvas.scroll_rect_up(MARGIN, y, self.cols * cw, height * ch, n * ch, self.paper);
            self.redraw_rows(canvas, bottom + 1 - n, bottom);
        }
        self.mark_rows(top, bottom);
    }
    /// Scroll rows `top..=bottom` down by `n`, blank rows entering at the top.
    fn scroll_down(&mut self, canvas: &mut Canvas, top: u32, bottom: u32, n: u32) {
        if top > bottom || bottom >= self.rows {
            return;
        }
        let n = n.min(bottom - top + 1);
        let w = self.cols as usize;
        let blank = self.erased();
        let region = &mut self.cells[top as usize * w..(bottom as usize + 1) * w];
        region.rotate_right(n as usize * w);
        region[..n as usize * w].fill(blank);
        self.redraw_rows(canvas, top, bottom);
    }
    /// Line feed without carriage return (`IND`): down a row, scrolling the
    /// region at its bottom margin.
    fn index(&mut self, canvas: &mut Canvas) -> bool {
        self.pending_wrap = false;
        if self.row == self.bottom {
            self.scroll_up(canvas, self.top, self.bottom, 1);
            true
        } else {
            if self.row + 1 < self.rows {
                self.row += 1;
            }
            false
        }
    }
    /// `RI`: up a row, scrolling the region down at its top margin.
    fn reverse_index(&mut self, canvas: &mut Canvas) {
        self.pending_wrap = false;
        if self.row == self.top {
            self.scroll_down(canvas, self.top, self.bottom, 1);
        } else {
            self.row = self.row.saturating_sub(1);
        }
    }
    fn enter_alt(&mut self, canvas: &mut Canvas) {
        if self.alt.is_some() {
            return;
        }
        let blank = self.blank();
        let cells = core::mem::replace(&mut self.cells, vec![blank; (self.cols * self.rows) as usize]);
        self.alt = Some(Saved {
            cells,
            col: self.col,
            row: self.row,
        });
        self.view = 0;
        self.redraw(canvas);
        self.mark_all();
    }
    fn leave_alt(&mut self, canvas: &mut Canvas) {
        let Some(saved) = self.alt.take() else { return };
        if saved.cells.len() == self.cells.len() {
            self.cells = saved.cells;
        }
        self.col = saved.col.min(self.cols.saturating_sub(1));
        self.row = saved.row.min(self.rows.saturating_sub(1));
        self.top = 0;
        self.bottom = self.rows.saturating_sub(1);
        self.pending_wrap = false;
        self.view = 0;
        self.redraw(canvas);
        self.mark_all();
    }
    fn set_mode(&mut self, canvas: &mut Canvas, on: bool) {
        for index in 0..=self.param_at {
            let mode = self.params[index];
            if self.private == b'?' {
                match mode {
                    7 => self.autowrap = on,
                    25 => self.cursor_visible = on,
                    47 | 1047 | 1049 => {
                        if on {
                            if mode == 1049 {
                                self.save_cursor();
                            }
                            self.enter_alt(canvas);
                        } else {
                            self.leave_alt(canvas);
                            if mode == 1049 {
                                self.restore_cursor();
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    fn save_cursor(&mut self) {
        self.saved_cursor = Cursor {
            col: self.col,
            row: self.row,
            attrs: self.attrs,
            g0_graphics: self.g0_graphics,
        };
    }
    fn restore_cursor(&mut self) {
        let saved = self.saved_cursor;
        self.col = saved.col.min(self.cols.saturating_sub(1));
        self.row = saved.row.min(self.rows.saturating_sub(1));
        self.attrs = saved.attrs;
        self.g0_graphics = saved.g0_graphics;
        self.pending_wrap = false;
        self.apply_attrs();
    }
    /// Finish a control sequence (`ESC [ ... final`).
    fn escape_sequence(&mut self, canvas: &mut Canvas, final_byte: u8) {
        if self.private != 0 && self.private != b'?' {
            return; // `CSI > c` and other queries: nothing to answer with
        }
        let count = self.param(0, 1);
        let last_col = self.cols.saturating_sub(1);
        let last_row = self.rows.saturating_sub(1);
        if !matches!(final_byte, b'm') {
            self.pending_wrap = false;
        }
        match final_byte {
            b'm' => self.sgr(),
            b'h' => self.set_mode(canvas, true),
            b'l' => self.set_mode(canvas, false),
            _ if self.private == b'?' => {}
            b'A' => self.row = self.row.saturating_sub(count).max(if self.row >= self.top { self.top } else { 0 }),
            b'B' | b'e' => {
                let limit = if self.row <= self.bottom { self.bottom } else { last_row };
                self.row = self.row.saturating_add(count).min(limit);
            }
            b'C' | b'a' => self.col = self.col.saturating_add(count).min(last_col),
            b'D' => self.col = self.col.saturating_sub(count),
            b'E' => {
                self.row = self.row.saturating_add(count).min(last_row);
                self.col = 0;
            }
            b'F' => {
                self.row = self.row.saturating_sub(count);
                self.col = 0;
            }
            b'G' | b'`' => self.col = (count - 1).min(last_col),
            b'd' => self.row = (count - 1).min(last_row),
            b'H' | b'f' => {
                self.row = (self.param(0, 1) - 1).min(last_row);
                self.col = (self.param(1, 1) - 1).min(last_col);
            }
            b'J' => {
                let (col, row) = (self.col, self.row);
                match self.param(0, 0) {
                    0 => {
                        self.erase_cells(canvas, row, col, self.cols);
                        for r in row + 1..self.rows {
                            self.erase_cells(canvas, r, 0, self.cols);
                        }
                    }
                    1 => {
                        for r in 0..row {
                            self.erase_cells(canvas, r, 0, self.cols);
                        }
                        self.erase_cells(canvas, row, 0, col + 1);
                    }
                    2 | 3 => {
                        for r in 0..self.rows {
                            self.erase_cells(canvas, r, 0, self.cols);
                        }
                        if self.param(0, 0) == 3 {
                            self.history.clear();
                        }
                    }
                    _ => {}
                }
            }
            b'K' => {
                let (col, row) = (self.col, self.row);
                match self.param(0, 0) {
                    0 => self.erase_cells(canvas, row, col, self.cols),
                    1 => self.erase_cells(canvas, row, 0, col + 1),
                    2 => self.erase_cells(canvas, row, 0, self.cols),
                    _ => {}
                }
            }
            b'X' => {
                let (col, row) = (self.col, self.row);
                self.erase_cells(canvas, row, col, col.saturating_add(count));
            }
            b'@' | b'P' => {
                // Insert or delete characters, shifting the rest of the row.
                let row = self.row;
                let start = (row * self.cols) as usize;
                let line = &mut self.cells[start..start + self.cols as usize];
                let at = self.col as usize;
                let n = (count as usize).min(line.len() - at);
                let blank = Cell {
                    byte: b' ',
                    fg: self.ink,
                    bg: self.paper,
                };
                if final_byte == b'@' {
                    line[at..].rotate_right(n);
                    line[at..at + n].fill(blank);
                } else {
                    line[at..].rotate_left(n);
                    let end = line.len();
                    line[end - n..].fill(blank);
                }
                self.redraw_rows(canvas, row, row);
            }
            b'L' | b'M' => {
                if self.row >= self.top && self.row <= self.bottom {
                    if final_byte == b'L' {
                        self.scroll_down(canvas, self.row, self.bottom, count);
                    } else {
                        // Deleting lines never feeds the scrollback.
                        let saved = self.alt.is_none() && self.row == 0 && self.bottom == last_row;
                        if saved {
                            let n = count.min(self.bottom - self.row + 1);
                            let w = self.cols as usize;
                            let blank = self.erased();
                            let region = &mut self.cells[..];
                            region.rotate_left(n as usize * w);
                            let start = region.len() - n as usize * w;
                            region[start..].fill(blank);
                            self.redraw_rows(canvas, 0, last_row);
                        } else {
                            self.scroll_up(canvas, self.row, self.bottom, count);
                        }
                    }
                    self.col = 0;
                }
            }
            b'S' => self.scroll_up(canvas, self.top, self.bottom, count),
            b'T' => self.scroll_down(canvas, self.top, self.bottom, count),
            b'r' => {
                let top = self.param(0, 1) - 1;
                let bottom = (self.param(1, self.rows as u16) - 1).min(last_row);
                if top < bottom {
                    self.top = top;
                    self.bottom = bottom;
                    self.col = 0;
                    self.row = 0;
                }
            }
            b's' => self.save_cursor(),
            b'u' => self.restore_cursor(),
            _ => {}
        }
    }
    /// Text columns.
    pub const fn cols(&self) -> u32 {
        self.cols
    }
    /// Text rows.
    pub const fn rows(&self) -> u32 {
        self.rows
    }
    /// Default foreground colour.
    pub const fn foreground(&self) -> Rgb {
        self.foreground
    }
    /// Default background colour.
    pub const fn background(&self) -> Rgb {
        self.background
    }
    /// Move the logical cursor, clamping to the grid.
    pub fn set_cursor(&mut self, col: u32, row: u32) {
        self.col = col.min(self.cols.saturating_sub(1));
        self.row = row.min(self.rows.saturating_sub(1));
        self.pending_wrap = false;
    }
    /// Logical cursor cell.
    pub const fn cursor(&self) -> (u32, u32) {
        (self.col, self.row)
    }
    fn blank(&self) -> Cell {
        Cell {
            byte: b' ',
            fg: self.foreground,
            bg: self.background,
        }
    }
    /// Clear visible text and scrollback, resetting the insertion point.
    pub fn clear(&mut self, canvas: &mut Canvas) {
        let blank = self.blank();
        self.alt = None;
        self.cells.fill(blank);
        self.history.clear();
        self.col = 0;
        self.row = 0;
        self.view = 0;
        self.attrs = Attrs::default();
        self.ink = self.foreground;
        self.paper = self.background;
        self.escape = 0;
        self.utf8_left = 0;
        self.top = 0;
        self.bottom = self.rows.saturating_sub(1);
        self.cursor_visible = true;
        self.autowrap = true;
        self.pending_wrap = false;
        self.g0_graphics = false;
        self.g1_graphics = false;
        self.shift_out = false;
        canvas.clear(self.background);
        self.paint_cursor(canvas);
        self.mark_all();
    }
    fn cell(&self) -> Option<Cell> {
        self.cells
            .get((self.row * self.cols + self.col) as usize)
            .copied()
    }
    /// Restore the cell beneath the visible cursor before another operation.
    pub fn erase_cursor(&self, canvas: &mut Canvas) {
        if self.view == 0 {
            if let Some(cell) = self.cell() {
                self.draw_cell(canvas, self.col, self.row, cell);
            }
        }
    }
    /// Paint an underline at the insertion point when viewing live output.
    pub fn paint_cursor(&self, canvas: &mut Canvas) {
        if self.view == 0 && self.cursor_visible {
            let (x, y, w, h) = self.cell_rect(self.col, self.row);
            canvas.fill_rect(
                x,
                y + h.saturating_sub(3),
                w.saturating_sub(2),
                2,
                self.foreground,
            );
        }
    }
    /// Scroll the viewport in lines; positive values look into history.
    pub fn scroll_view(&mut self, canvas: &mut Canvas, lines: i32) {
        self.view = if lines >= 0 {
            self.view
                .saturating_add(lines as usize)
                .min(self.history.len())
        } else {
            self.view.saturating_sub(lines.unsigned_abs() as usize)
        };
        self.redraw(canvas);
    }
    fn redraw(&self, canvas: &mut Canvas) {
        for y in 0..self.rows as usize {
            let index = self.history.len() + y - self.view;
            for x in 0..self.cols as usize {
                let cell = if index < self.history.len() {
                    self.history[index].get(x).copied().unwrap_or(self.blank())
                } else {
                    self.cells[(index - self.history.len()) * self.cols as usize + x]
                };
                self.draw_cell(canvas, x as u32, y as u32, cell);
            }
        }
        self.paint_cursor(canvas);
    }
    fn live(&mut self, canvas: &mut Canvas) -> bool {
        if self.view != 0 {
            self.view = 0;
            self.redraw(canvas);
            self.mark_all();
            true
        } else {
            false
        }
    }
    /// A newline as the console has always written it: carriage return and
    /// line feed together, scrolling at the bottom of the scrolling region.
    fn newline(&mut self, canvas: &mut Canvas) -> bool {
        self.col = 0;
        if self.cols == 0 {
            return false;
        }
        self.index(canvas)
    }
    /// Erase the previous character in the current row.
    pub fn backspace(&mut self, canvas: &mut Canvas) {
        self.live(canvas);
        self.erase_cursor(canvas);
        if self.col > 0 {
            self.col -= 1;
            let index = (self.row * self.cols + self.col) as usize;
            self.cells[index] = self.blank();
            self.font.draw(
                canvas,
                self.col,
                self.row,
                b' ',
                self.foreground,
                self.background,
            );
        }
        self.paint_cursor(canvas);
    }
    /// Write with default terminal colours. Returns whether the whole view changed.
    pub fn write(&mut self, canvas: &mut Canvas, text: &str) -> bool {
        self.write_inner(canvas, text)
    }
    /// Write coloured cells, keeping scrollback and cursor state consistent.
    pub fn write_colored(&mut self, canvas: &mut Canvas, text: &str, fg: Rgb, bg: Rgb) -> bool {
        self.ink = fg;
        self.paper = bg;
        self.write_inner(canvas, text)
    }
    /// The cell byte for a character: ASCII as itself, box drawing and
    /// blocks as drawn glyphs, anything else the font lacks as `?`.
    fn glyph(&self, c: u32) -> u8 {
        let graphics = if self.shift_out { self.g1_graphics } else { self.g0_graphics };
        if graphics && (0x60..=0x7e).contains(&c) {
            return match c as u8 {
                b'j' => GLYPH_LINES | UP | LEFT,
                b'k' => GLYPH_LINES | DOWN | LEFT,
                b'l' => GLYPH_LINES | DOWN | RIGHT,
                b'm' => GLYPH_LINES | UP | RIGHT,
                b'n' => GLYPH_LINES | UP | DOWN | LEFT | RIGHT,
                b'q' | b'o' | b'p' | b'r' | b's' => GLYPH_LINES | LEFT | RIGHT,
                b't' => GLYPH_LINES | UP | DOWN | RIGHT,
                b'u' => GLYPH_LINES | UP | DOWN | LEFT,
                b'v' => GLYPH_LINES | UP | LEFT | RIGHT,
                b'w' => GLYPH_LINES | DOWN | LEFT | RIGHT,
                b'x' => GLYPH_LINES | UP | DOWN,
                b'a' => GLYPH_SHADE + 1,
                b'`' => b'*',
                b'~' => b'.',
                b'f' => b'o',
                b'g' => b'#',
                b'h' => GLYPH_SHADE,
                b'0' => GLYPH_FULL,
                b'y' => b'<',
                b'z' => b'>',
                b'{' => b'n',
                b'|' => b'!',
                b'}' => b'f',
                _ => b'?',
            };
        }
        match c {
            0x20..=0x7e => c as u8,
            0x2500 | 0x2501 | 0x2504 | 0x2505 | 0x2508 | 0x2509 | 0x254C | 0x254D | 0x2550 => GLYPH_LINES | LEFT | RIGHT,
            0x2502 | 0x2503 | 0x2506 | 0x2507 | 0x250A | 0x250B | 0x254E | 0x254F | 0x2551 => GLYPH_LINES | UP | DOWN,
            0x250C..=0x250F | 0x2552..=0x2554 | 0x256D => GLYPH_LINES | DOWN | RIGHT,
            0x2510..=0x2513 | 0x2555..=0x2557 | 0x256E => GLYPH_LINES | DOWN | LEFT,
            0x2514..=0x2517 | 0x2558..=0x255A | 0x2570 => GLYPH_LINES | UP | RIGHT,
            0x2518..=0x251B | 0x255B..=0x255D | 0x256F => GLYPH_LINES | UP | LEFT,
            0x251C..=0x2523 | 0x255E..=0x2560 => GLYPH_LINES | UP | DOWN | RIGHT,
            0x2524..=0x252B | 0x2561..=0x2563 => GLYPH_LINES | UP | DOWN | LEFT,
            0x252C..=0x2533 | 0x2564..=0x2566 => GLYPH_LINES | DOWN | LEFT | RIGHT,
            0x2534..=0x253B | 0x2567..=0x2569 => GLYPH_LINES | UP | LEFT | RIGHT,
            0x253C..=0x254B | 0x256A..=0x256C => GLYPH_LINES | UP | DOWN | LEFT | RIGHT,
            0x2574 | 0x2578 => GLYPH_LINES | LEFT,
            0x2575 | 0x2579 => GLYPH_LINES | UP,
            0x2576 | 0x257A => GLYPH_LINES | RIGHT,
            0x2577 | 0x257B => GLYPH_LINES | DOWN,
            0x2580 => GLYPH_UPPER,
            0x2584 => GLYPH_LOWER,
            0x2581..=0x2583 => GLYPH_LOWER,
            0x2585..=0x2588 | 0x2589..=0x258F | 0x25A0 => GLYPH_FULL,
            0x2591 => GLYPH_SHADE,
            0x2592 => GLYPH_SHADE + 1,
            0x2593 => GLYPH_SHADE + 2,
            0x00B7 | 0x2219 | 0x22C5 => b'.',
            0x2022 | 0x25CF | 0x25C6 | 0x2666 => b'*',
            0x2190 | 0x25C0 | 0x25C2 => b'<',
            0x2192 | 0x25B6 | 0x25B8 => b'>',
            0x2191 | 0x25B2 => b'^',
            0x2193 | 0x25BC => b'v',
            0x00A0 | 0x2000..=0x200A => b' ',
            0x2010..=0x2015 | 0x2212 => b'-',
            0x2018 | 0x2019 => b'\'',
            0x201C | 0x201D => b'"',
            0x2026 => b'.',
            _ => b'?',
        }
    }
    fn print(&mut self, canvas: &mut Canvas, c: u32) -> bool {
        let mut scrolled = false;
        if self.pending_wrap {
            self.pending_wrap = false;
            scrolled |= self.newline(canvas);
        }
        let byte = self.glyph(c);
        let cell = Cell {
            byte,
            fg: self.ink,
            bg: self.paper,
        };
        let (col, row) = (self.col, self.row);
        self.put(canvas, col, row, cell);
        if self.col + 1 < self.cols {
            self.col += 1;
        } else if !self.autowrap {
            // Stay on the last column, overwriting it.
        } else if self.alt.is_some() {
            // A full-screen program's terminal wraps late (`xenl`): writing
            // the bottom-right cell must not scroll the screen.
            self.pending_wrap = true;
        } else {
            self.col = self.cols;
            scrolled |= self.newline(canvas);
        }
        scrolled
    }
    fn write_inner(&mut self, canvas: &mut Canvas, text: &str) -> bool {
        let mut scrolled = self.live(canvas);
        self.erase_cursor(canvas);
        self.mark(self.row);
        if self.cols == 0 || self.rows == 0 {
            return scrolled;
        }
        for byte in text.bytes() {
            match self.escape {
                0 => {}
                1 => {
                    self.escape = 0;
                    match byte {
                        b'[' => {
                            self.escape = 2;
                            self.params = [0; 16];
                            self.param_at = 0;
                            self.private = 0;
                        }
                        b']' | b'P' | b'_' | b'^' | b'X' => self.escape = 3,
                        b'(' | b')' => {
                            self.charset_slot = byte;
                            self.escape = 5;
                        }
                        b'#' | b'%' | b' ' | b'*' | b'+' => self.escape = 6,
                        b'7' => self.save_cursor(),
                        b'8' => self.restore_cursor(),
                        b'D' => scrolled |= self.index(canvas),
                        b'E' => scrolled |= self.newline(canvas),
                        b'M' => self.reverse_index(canvas),
                        b'c' => {
                            self.clear(canvas);
                            scrolled = true;
                        }
                        _ => {} // ESC = and ESC > (keypad modes) and the rest
                    }
                    continue;
                }
                2 => {
                    match byte {
                        b'0'..=b'9' => {
                            self.params[self.param_at] = self.params[self.param_at]
                                .saturating_mul(10)
                                .saturating_add((byte - b'0') as u16);
                        }
                        b';' | b':' => {
                            if self.param_at < self.params.len() - 1 {
                                self.param_at += 1;
                            }
                        }
                        b'?' | b'>' | b'=' | b'<' => self.private = byte,
                        0x20..=0x2f => {} // intermediates
                        0x40..=0x7e => {
                            self.escape = 0;
                            self.escape_sequence(canvas, byte);
                        }
                        0x1b => self.escape = 1,
                        _ => {}
                    }
                    continue;
                }
                3 => {
                    match byte {
                        0x07 => self.escape = 0,
                        0x1b => self.escape = 4,
                        _ => {}
                    }
                    continue;
                }
                4 => {
                    // `ESC \` ends the string; any other ESC starts afresh.
                    self.escape = if byte == b'\\' { 0 } else { 3 };
                    continue;
                }
                5 => {
                    let graphics = byte == b'0';
                    if self.charset_slot == b'(' {
                        self.g0_graphics = graphics;
                    } else {
                        self.g1_graphics = graphics;
                    }
                    self.escape = 0;
                    continue;
                }
                _ => {
                    self.escape = 0;
                    continue;
                }
            }
            // UTF-8: gather a character before printing it.
            if self.utf8_left > 0 {
                if byte & 0xC0 == 0x80 {
                    self.utf8 = (self.utf8 << 6) | (byte & 0x3F) as u32;
                    self.utf8_left -= 1;
                    if self.utf8_left == 0 {
                        let c = self.utf8;
                        scrolled |= self.print(canvas, c);
                    }
                    continue;
                }
                self.utf8_left = 0;
                scrolled |= self.print(canvas, '?' as u32);
            }
            match byte {
                0x1b => self.escape = 1,
                b'\n' | 0x0b | 0x0c => scrolled |= self.newline(canvas),
                b'\r' => {
                    self.col = 0;
                    self.pending_wrap = false;
                }
                0x08 => {
                    self.col = self.col.saturating_sub(1);
                    self.pending_wrap = false;
                }
                b'\t' => {
                    if self.pending_wrap {
                        continue;
                    }
                    let stop = ((self.col / 8 + 1) * 8).min(self.cols - 1);
                    if self.alt.is_some() {
                        self.col = stop;
                    } else {
                        // The main screen fills the gap, so the line editor's
                        // idea of what is on the row stays true.
                        let spaces = 8 - self.col % 8;
                        for _ in 0..spaces {
                            scrolled |= self.print(canvas, ' ' as u32);
                        }
                    }
                }
                0x0e => self.shift_out = true,
                0x0f => self.shift_out = false,
                0x00..=0x1f | 0x7f => {}
                0x80..=0xbf => scrolled |= self.print(canvas, '?' as u32),
                0xc0..=0xdf => {
                    self.utf8 = (byte & 0x1F) as u32;
                    self.utf8_left = 1;
                }
                0xe0..=0xef => {
                    self.utf8 = (byte & 0x0F) as u32;
                    self.utf8_left = 2;
                }
                0xf0..=0xf7 => {
                    self.utf8 = (byte & 0x07) as u32;
                    self.utf8_left = 3;
                }
                0xf8..=0xff => scrolled |= self.print(canvas, '?' as u32),
                _ => scrolled |= self.print(canvas, byte as u32),
            }
        }
        self.mark(self.row);
        self.paint_cursor(canvas);
        scrolled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn history_and_live_cells_are_independent() {
        let mut pixels = vec![0u32; 72 * 98];
        let mut c = unsafe { Canvas::from_raw(pixels.as_mut_ptr() as *mut u8, 72, 98, 288) };
        let mut grid = TextGrid::new(&c, 0xffffff, 0);
        grid.write(&mut c, "one\ntwo\ntri\nfour\n");
        assert!(!grid.history.is_empty());
        let cursor = grid.cursor();
        let live = grid.cells.iter().map(|c| c.byte).collect::<Vec<_>>();
        grid.scroll_view(&mut c, 20);
        assert_eq!(grid.cursor(), cursor);
        assert_eq!(grid.cells.iter().map(|c| c.byte).collect::<Vec<_>>(), live);
        grid.write(&mut c, "x");
        assert_eq!(grid.view, 0);
        assert!(grid.history.len() <= 512);
    }
    #[test]
    fn history_is_bounded_and_clear_resets_state() {
        let mut pixels = vec![0u32; 72 * 98];
        let mut c = unsafe { Canvas::from_raw(pixels.as_mut_ptr() as *mut u8, 72, 98, 288) };
        let mut grid = TextGrid::new(&c, 0xffffff, 0);
        for _ in 0..600 {
            grid.write(&mut c, "x\n");
        }
        assert_eq!(grid.history.len(), 512);
        grid.clear(&mut c);
        assert!(grid.history.is_empty());
        assert_eq!(grid.cursor(), (0, 0));
    }
    #[test]
    fn font_changes_retain_output_and_cursor_is_in_bounds() {
        let mut pixels = vec![0u32; 640 * 480];
        let mut canvas =
            unsafe { Canvas::from_raw(pixels.as_mut_ptr() as *mut u8, 640, 480, 2560) };
        let mut grid = TextGrid::new(&canvas, 0xE3E8EE, 0x101216);
        grid.clear(&mut canvas);
        grid.write(&mut canvas, "first line\nsecond line\n");
        for font in [
            TerminalFont::Large,
            TerminalFont::Small,
            TerminalFont::Normal,
        ] {
            assert!(grid.set_font(&mut canvas, font));
            let text = grid
                .history
                .iter()
                .flatten()
                .chain(grid.cells.iter())
                .filter(|cell| cell.byte != b' ')
                .map(|cell| cell.byte)
                .collect::<Vec<_>>();
            assert!(text.windows(9).any(|s| s == b"firstline"));
            assert!(text.windows(10).any(|s| s == b"secondline"));
            assert!(grid.col < grid.cols && grid.row < grid.rows);
            let (x, y, w, h) = grid.cell_rect(grid.col, grid.row);
            assert!(x + w <= canvas.width() && y + h <= canvas.height());
        }
    }
    #[test]
    fn split_style_sequences_do_not_occupy_cells_or_damage_margins() {
        let mut pixels = vec![0u32; 72 * 98];
        let mut canvas = unsafe { Canvas::from_raw(pixels.as_mut_ptr() as *mut u8, 72, 98, 288) };
        let mut grid = TextGrid::new(&canvas, 0xE3E8EE, 0x101216);
        grid.clear(&mut canvas);
        grid.write(&mut canvas, "\x1b[3");
        grid.write(&mut canvas, "1mRed\x1b[0m\n");
        assert_eq!(grid.cells[0].byte, b'R');
        assert_eq!(grid.cells[0].fg, 0xFFA4A4);
        for _ in 0..10 {
            grid.write(&mut canvas, "ok\n");
        }
        assert_eq!(canvas.pixel(0, 0), Some(0x101216));
        assert_eq!(canvas.pixel(15, 40), Some(0x101216));
        assert_eq!(canvas.pixel(71, 97), Some(0x101216));
    }
    #[test]
    fn erase_line_and_cursor_forward_redraw_in_place() {
        let mut pixels = vec![0u32; 640 * 480];
        let mut canvas =
            unsafe { Canvas::from_raw(pixels.as_mut_ptr() as *mut u8, 640, 480, 2560) };
        let mut grid = TextGrid::new(&canvas, 0xFFFFFF, 0);
        grid.write(&mut canvas, "hello world");
        // Back to the start of the row and erase: what a client redrawing an
        // input line writes (`\r` then `ESC[0K`).
        grid.write(&mut canvas, "\r\x1b[0K");
        assert_eq!(grid.cursor(), (0, 0));
        assert!(grid.cells.iter().all(|cell| cell.byte == b' '));
        // Cursor forward leaves the cells it passes alone; the next character
        // lands where the cursor stopped.
        grid.write(&mut canvas, "ab\x1b[3Ccd");
        assert_eq!(grid.cursor(), (7, 0));
        assert_eq!((grid.cells[0].byte, grid.cells[1].byte), (b'a', b'b'));
        assert!(grid.cells[2..5].iter().all(|cell| cell.byte == b' '));
        assert_eq!((grid.cells[5].byte, grid.cells[6].byte), (b'c', b'd'));
    }
    #[test]
    fn tabs_align_columns_without_rendering_placeholder_glyphs() {
        let mut pixels = vec![0u32; 640 * 480];
        let mut canvas =
            unsafe { Canvas::from_raw(pixels.as_mut_ptr() as *mut u8, 640, 480, 2560) };
        let mut grid = TextGrid::new(&canvas, 0xFFFFFF, 0);
        grid.write(&mut canvas, "a\tb");
        assert_eq!(grid.cursor(), (9, 0));
        assert_eq!(grid.cells[8].byte, b'b');
        assert!(grid.cells[1..8].iter().all(|cell| cell.byte == b' '));
    }
    fn text(grid: &TextGrid, row: u32) -> alloc::string::String {
        let w = grid.cols as usize;
        grid.cells[row as usize * w..(row as usize + 1) * w]
            .iter()
            .map(|c| c.byte as char)
            .collect::<alloc::string::String>()
            .trim_end()
            .into()
    }
    #[test]
    fn cursor_addressing_and_erase_display() {
        let mut pixels = vec![0u32; 640 * 480];
        let mut canvas = unsafe { Canvas::from_raw(pixels.as_mut_ptr() as *mut u8, 640, 480, 2560) };
        let mut grid = TextGrid::new(&canvas, 0xFFFFFF, 0);
        grid.write(&mut canvas, "junk\njunk\x1b[H\x1b[2J\x1b[3;5Hxy\x1b[1;1Ha");
        assert_eq!(text(&grid, 0), "a");
        assert_eq!(text(&grid, 1), "");
        assert_eq!(text(&grid, 2), "    xy");
        assert_eq!(grid.cursor(), (1, 0));
        grid.write(&mut canvas, "\x1b[3;6H\x1b[1P");
        assert_eq!(text(&grid, 2), "    x");
        grid.write(&mut canvas, "\x1b[3;5H\x1b[2@");
        assert_eq!(text(&grid, 2), "      x");
    }
    #[test]
    fn scrolling_region_and_insert_delete_lines() {
        let mut pixels = vec![0u32; 640 * 480];
        let mut canvas = unsafe { Canvas::from_raw(pixels.as_mut_ptr() as *mut u8, 640, 480, 2560) };
        let mut grid = TextGrid::new(&canvas, 0xFFFFFF, 0);
        grid.write(&mut canvas, "\x1b[?1049h\x1b[1;1H0\x1b[2;1H1\x1b[3;1H2\x1b[4;1H3\x1b[5;1H4");
        grid.write(&mut canvas, "\x1b[2;4r\x1b[4;1H\n");
        assert_eq!((text(&grid, 0), text(&grid, 1), text(&grid, 2), text(&grid, 3), text(&grid, 4)),
            ("0".into(), "2".into(), "3".into(), "".into(), "4".into()));
        grid.write(&mut canvas, "\x1b[2;1H\x1b[L");
        assert_eq!((text(&grid, 1), text(&grid, 2), text(&grid, 3)), ("".into(), "2".into(), "3".into()));
        grid.write(&mut canvas, "\x1b[2;1H\x1b[M");
        assert_eq!((text(&grid, 1), text(&grid, 2), text(&grid, 4)), ("2".into(), "3".into(), "4".into()));
        assert!(grid.history.is_empty());
    }
    #[test]
    fn alternate_screen_restores_the_main_one() {
        let mut pixels = vec![0u32; 640 * 480];
        let mut canvas = unsafe { Canvas::from_raw(pixels.as_mut_ptr() as *mut u8, 640, 480, 2560) };
        let mut grid = TextGrid::new(&canvas, 0xFFFFFF, 0);
        grid.write(&mut canvas, "$ prompt");
        grid.write(&mut canvas, "\x1b[?1049h\x1b[2Jfull screen\x1b[?1049l");
        assert_eq!(text(&grid, 0), "$ prompt");
        assert_eq!(grid.cursor(), (8, 0));
    }
    #[test]
    fn bottom_right_cell_in_the_alternate_screen_does_not_scroll() {
        let mut pixels = vec![0u32; 640 * 480];
        let mut canvas = unsafe { Canvas::from_raw(pixels.as_mut_ptr() as *mut u8, 640, 480, 2560) };
        let mut grid = TextGrid::new(&canvas, 0xFFFFFF, 0);
        let (cols, rows) = (grid.cols, grid.rows);
        grid.write(&mut canvas, "\x1b[?1049h\x1b[1;1Htop");
        let at = alloc::format!("\x1b[{};{}HZ", rows, cols);
        grid.write(&mut canvas, &at);
        assert_eq!(text(&grid, 0), "top");
        assert_eq!(grid.cells[(rows * cols - 1) as usize].byte, b'Z');
    }
    #[test]
    fn colours_and_line_drawing() {
        let mut pixels = vec![0u32; 640 * 480];
        let mut canvas = unsafe { Canvas::from_raw(pixels.as_mut_ptr() as *mut u8, 640, 480, 2560) };
        let mut grid = TextGrid::new(&canvas, 0xFFFFFF, 0);
        grid.write(&mut canvas, "\x1b[38;5;196;48;2;1;2;3mA\x1b[7mB\x1b[0m\x1b(0lqk\x1b(B─│x");
        assert_eq!(grid.cells[0].fg, 0xFF0000);
        assert_eq!(grid.cells[0].bg, 0x010203);
        assert_eq!((grid.cells[1].fg, grid.cells[1].bg), (0x010203, 0xFF0000));
        assert_eq!(grid.cells[2].byte, GLYPH_LINES | DOWN | RIGHT);
        assert_eq!(grid.cells[3].byte, GLYPH_LINES | LEFT | RIGHT);
        assert_eq!(grid.cells[5].byte, GLYPH_LINES | LEFT | RIGHT);
        assert_eq!(grid.cells[6].byte, GLYPH_LINES | UP | DOWN);
        assert_eq!(grid.cells[7].byte, b'x');
    }
}
