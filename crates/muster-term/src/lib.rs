use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::Processor;
use alacritty_terminal::vte::ansi::{
    Color as AlacrittyColor, CursorShape as AlacrittyCursorShape, NamedColor,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Color {
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CellFlags {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
    pub dim: bool,
    pub strikethrough: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Cell {
    pub text: String,
    pub fg: Color,
    pub bg: Color,
    pub flags: CellFlags,
    pub wide: bool,
    pub wide_spacer: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            text: " ".to_string(),
            fg: Color::Default,
            bg: Color::Default,
            flags: CellFlags::default(),
            wide: false,
            wide_spacer: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum CursorShape {
    Block,
    Underline,
    Bar,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CursorState {
    pub row: u16,
    pub col: u16,
    pub visible: bool,
    pub shape: CursorShape,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GridSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Cell>,
    pub cursor: CursorState,
}

#[derive(Clone, Copy, Debug)]
struct EventProxy;

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(_) = event {
            // Terminal-originated writes (color/clipboard query replies) are
            // intentionally not forwarded to the child for now.
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Size {
    cols: usize,
    rows: usize,
}

impl Size {
    fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols: usize::from(cols.max(1)),
            rows: usize::from(rows.max(1)),
        }
    }
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

pub struct TermEmulator {
    term: Term<EventProxy>,
    processor: Processor,
    cols: u16,
    rows: u16,
    cursor_override: Option<CursorState>,
    app_cursor_keys_override: Option<bool>,
}

impl TermEmulator {
    pub fn new(cols: u16, rows: u16, scrollback_lines: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let config = Config {
            scrolling_history: scrollback_lines,
            ..Config::default()
        };
        Self {
            term: Term::new(config, &Size::new(cols, rows), EventProxy),
            processor: Processor::new(),
            cols,
            rows,
            cursor_override: None,
            app_cursor_keys_override: None,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.cursor_override = None;
        self.processor.advance(&mut self.term, bytes);
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        self.cols = cols;
        self.rows = rows;
        self.term.resize(Size::new(cols, rows));
    }

    pub fn snapshot(&self) -> GridSnapshot {
        let content = self.term.renderable_content();
        let cols = self.cols;
        let rows = self.rows;
        let mut cells = vec![Cell::default(); usize::from(cols) * usize::from(rows)];

        for indexed in content.display_iter {
            let line = indexed.point.line.0;
            let col = indexed.point.column.0;
            if line < 0 || col >= usize::from(cols) {
                continue;
            }
            let row = line as usize;
            if row >= usize::from(rows) {
                continue;
            }
            cells[row * usize::from(cols) + col] = convert_cell(indexed.cell);
        }

        let cursor_row = clamp_line(content.cursor.point.line, rows);
        let cursor_col = clamp_column(content.cursor.point.column, cols);
        GridSnapshot {
            cols,
            rows,
            cells,
            cursor: self.cursor_override.unwrap_or(CursorState {
                row: cursor_row,
                col: cursor_col,
                visible: content.cursor.shape != AlacrittyCursorShape::Hidden,
                shape: convert_cursor_shape(content.cursor.shape),
            }),
        }
    }

    pub fn history_len(&self) -> usize {
        self.term.grid().history_size()
    }

    pub fn snapshot_lines(&self) -> Vec<Vec<Cell>> {
        let grid = self.term.grid();
        let mut lines = Vec::with_capacity(grid.total_lines());
        let start = grid.topmost_line();
        let end = grid.bottommost_line();
        for line in start.0..=end.0 {
            let mut row = Vec::with_capacity(grid.columns());
            for col in 0..grid.columns() {
                row.push(convert_cell(&grid[Point::new(Line(line), Column(col))]));
            }
            lines.push(row);
        }
        lines
    }

    pub fn app_cursor_keys(&self) -> bool {
        self.app_cursor_keys_override
            .unwrap_or_else(|| self.term.mode().contains(TermMode::APP_CURSOR))
    }

    pub fn set_cursor(&mut self, cursor: CursorState) {
        self.cursor_override = Some(cursor);
    }

    pub fn set_app_cursor_keys(&mut self, app_cursor_keys: bool) {
        self.app_cursor_keys_override = Some(app_cursor_keys);
    }

    pub fn plain_text(&self) -> String {
        let snap = self.snapshot();
        let mut out = String::new();
        for row in 0..snap.rows {
            let mut line = String::new();
            for col in 0..snap.cols {
                let cell =
                    &snap.cells[usize::from(row) * usize::from(snap.cols) + usize::from(col)];
                if !cell.wide_spacer {
                    line.push_str(&cell.text);
                }
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }
}

pub fn cells_to_trimmed_string(cells: &[Cell]) -> String {
    let mut out = String::new();
    for cell in cells {
        if !cell.wide_spacer {
            out.push_str(&cell.text);
        }
    }
    out.trim_end().to_string()
}

fn clamp_line(line: Line, rows: u16) -> u16 {
    if line.0 <= 0 {
        0
    } else {
        u16::try_from(line.0)
            .unwrap_or(u16::MAX)
            .min(rows.saturating_sub(1))
    }
}

fn clamp_column(column: Column, cols: u16) -> u16 {
    u16::try_from(column.0)
        .unwrap_or(u16::MAX)
        .min(cols.saturating_sub(1))
}

fn convert_cell(cell: &alacritty_terminal::term::cell::Cell) -> Cell {
    let flags = cell.flags;
    let mut text = cell.c.to_string();
    if let Some(zerowidth) = cell.zerowidth() {
        text.extend(zerowidth.iter());
    }
    Cell {
        text,
        fg: convert_color(cell.fg, true),
        bg: convert_color(cell.bg, false),
        flags: CellFlags {
            bold: flags.contains(Flags::BOLD),
            italic: flags.contains(Flags::ITALIC),
            underline: flags.intersects(Flags::ALL_UNDERLINES),
            reverse: flags.contains(Flags::INVERSE),
            dim: flags.contains(Flags::DIM),
            strikethrough: flags.contains(Flags::STRIKEOUT),
        },
        wide: flags.contains(Flags::WIDE_CHAR),
        wide_spacer: flags.contains(Flags::WIDE_CHAR_SPACER),
    }
}

fn convert_color(color: AlacrittyColor, foreground: bool) -> Color {
    match color {
        AlacrittyColor::Spec(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
        AlacrittyColor::Indexed(index) => Color::Indexed(index),
        AlacrittyColor::Named(NamedColor::Foreground | NamedColor::BrightForeground)
            if foreground =>
        {
            Color::Default
        }
        AlacrittyColor::Named(NamedColor::Background) if !foreground => Color::Default,
        AlacrittyColor::Named(named) => {
            named_to_index(named).map_or(Color::Default, Color::Indexed)
        }
    }
}

fn named_to_index(color: NamedColor) -> Option<u8> {
    Some(match color {
        NamedColor::Black => 0,
        NamedColor::Red => 1,
        NamedColor::Green => 2,
        NamedColor::Yellow => 3,
        NamedColor::Blue => 4,
        NamedColor::Magenta => 5,
        NamedColor::Cyan => 6,
        NamedColor::White => 7,
        NamedColor::BrightBlack => 8,
        NamedColor::BrightRed => 9,
        NamedColor::BrightGreen => 10,
        NamedColor::BrightYellow => 11,
        NamedColor::BrightBlue => 12,
        NamedColor::BrightMagenta => 13,
        NamedColor::BrightCyan => 14,
        NamedColor::BrightWhite => 15,
        NamedColor::DimBlack => 0,
        NamedColor::DimRed => 1,
        NamedColor::DimGreen => 2,
        NamedColor::DimYellow => 3,
        NamedColor::DimBlue => 4,
        NamedColor::DimMagenta => 5,
        NamedColor::DimCyan => 6,
        NamedColor::DimWhite => 7,
        _ => return None,
    })
}

fn convert_cursor_shape(shape: AlacrittyCursorShape) -> CursorShape {
    match shape {
        AlacrittyCursorShape::Underline => CursorShape::Underline,
        AlacrittyCursorShape::Beam => CursorShape::Bar,
        AlacrittyCursorShape::Block
        | AlacrittyCursorShape::HollowBlock
        | AlacrittyCursorShape::Hidden => CursorShape::Block,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_text(snapshot: &GridSnapshot, row: u16) -> String {
        let mut text = String::new();
        for col in 0..snapshot.cols {
            let cell =
                &snapshot.cells[usize::from(row) * usize::from(snapshot.cols) + usize::from(col)];
            if !cell.wide_spacer {
                text.push_str(&cell.text);
            }
        }
        text.trim_end().to_string()
    }

    #[test]
    fn feed_prints_text() {
        let mut term = TermEmulator::new(10, 4, 100);
        term.feed(b"hello");
        assert_eq!(row_text(&term.snapshot(), 0), "hello");
    }

    #[test]
    fn csi_cursor_position_updates_cursor() {
        let mut term = TermEmulator::new(10, 4, 100);
        term.feed(b"\x1b[2;3H");
        assert_eq!(term.snapshot().cursor.row, 1);
        assert_eq!(term.snapshot().cursor.col, 2);
    }

    #[test]
    fn resize_updates_snapshot_size() {
        let mut term = TermEmulator::new(10, 4, 100);
        term.resize(12, 5);
        let snapshot = term.snapshot();
        assert_eq!(snapshot.cols, 12);
        assert_eq!(snapshot.rows, 5);
        assert_eq!(snapshot.cells.len(), 60);
    }

    #[test]
    fn wide_character_marks_leader_and_spacer() {
        let mut term = TermEmulator::new(10, 4, 100);
        term.feed("あ".as_bytes());
        let snapshot = term.snapshot();
        assert!(snapshot.cells[0].wide);
        assert!(snapshot.cells[1].wide_spacer);
    }

    #[test]
    fn sgr_updates_color_and_flags() {
        let mut term = TermEmulator::new(10, 4, 100);
        term.feed(b"\x1b[1;31mR");
        let snapshot = term.snapshot();
        assert_eq!(snapshot.cells[0].fg, Color::Indexed(1));
        assert!(snapshot.cells[0].flags.bold);
    }

    #[test]
    fn alternate_screen_restores_main_screen() {
        let mut term = TermEmulator::new(10, 4, 100);
        term.feed(b"main");
        term.feed(b"\x1b[?1049h");
        term.feed(b"\x1b[Halt");
        assert_eq!(row_text(&term.snapshot(), 0), "alt");
        term.feed(b"\x1b[?1049l");
        assert_eq!(row_text(&term.snapshot(), 0), "main");
    }

    #[test]
    fn app_cursor_mode_is_reported() {
        let mut term = TermEmulator::new(10, 4, 100);
        assert!(!term.app_cursor_keys());
        term.feed(b"\x1b[?1h");
        assert!(term.app_cursor_keys());
        term.feed(b"\x1b[?1l");
        assert!(!term.app_cursor_keys());
    }
}
