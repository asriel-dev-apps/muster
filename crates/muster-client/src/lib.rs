use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Stdout, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use muster_core::{AgentKind, AgentState, FocusDir, PaneId};
use muster_diff::{
    DiffEngine, DiffLine, DiffTarget, FileDiff, FileStatus, Hunk, SideBySideLine, ViewMode,
    file_hunk_offsets, hunk_count, side_by_side_pairs,
};
use muster_keys::{
    Action as KeyAction, BindTable, Direction as KeyDirection, Key, KeyChord, Mode as KeyMode, Mods,
};
use muster_proto::{
    ClientAction, LayoutView, NotifyBackend, PaneSnapshot, Request, ServerMsg, decode_bytes,
    encode_bytes, server_msg_from_line, to_line,
};
use muster_term::{Cell, CellFlags, Color as TermColor, GridSnapshot, TermEmulator};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{self, Event as CrosstermEvent, KeyCode, KeyEvent, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color as RatatuiColor, Modifier, Style};
use ratatui::widgets::Widget;
use thiserror::Error;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

mod theme;
use theme::{Theme, glyph};

pub mod input {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    pub fn is_quit(event: &KeyEvent) -> bool {
        let _ = event;
        false
    }

    pub fn encode_key(event: KeyEvent, app_cursor_keys: bool) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        if event.modifiers.contains(KeyModifiers::ALT) {
            bytes.push(0x1b);
        }

        match event.code {
            KeyCode::Char(ch) if event.modifiers.contains(KeyModifiers::CONTROL) => {
                let lower = ch.to_ascii_lowercase();
                if lower.is_ascii_lowercase() {
                    bytes.push(lower as u8 - b'a' + 1);
                } else {
                    return None;
                }
            }
            KeyCode::Char(ch) => bytes.extend_from_slice(ch.to_string().as_bytes()),
            KeyCode::Enter => bytes.push(b'\r'),
            KeyCode::Backspace => bytes.push(0x7f),
            KeyCode::Tab => bytes.push(b'\t'),
            KeyCode::BackTab => bytes.extend_from_slice(b"\x1b[Z"),
            KeyCode::Esc => bytes.push(0x1b),
            KeyCode::Up => bytes.extend_from_slice(cursor_seq(app_cursor_keys, b'A')),
            KeyCode::Down => bytes.extend_from_slice(cursor_seq(app_cursor_keys, b'B')),
            KeyCode::Right => bytes.extend_from_slice(cursor_seq(app_cursor_keys, b'C')),
            KeyCode::Left => bytes.extend_from_slice(cursor_seq(app_cursor_keys, b'D')),
            KeyCode::Home => bytes.extend_from_slice(if app_cursor_keys {
                b"\x1bOH"
            } else {
                b"\x1b[H"
            }),
            KeyCode::End => bytes.extend_from_slice(if app_cursor_keys {
                b"\x1bOF"
            } else {
                b"\x1b[F"
            }),
            KeyCode::PageUp => bytes.extend_from_slice(b"\x1b[5~"),
            KeyCode::PageDown => bytes.extend_from_slice(b"\x1b[6~"),
            KeyCode::Insert => bytes.extend_from_slice(b"\x1b[2~"),
            KeyCode::Delete => bytes.extend_from_slice(b"\x1b[3~"),
            KeyCode::F(1) => bytes.extend_from_slice(b"\x1bOP"),
            KeyCode::F(2) => bytes.extend_from_slice(b"\x1bOQ"),
            KeyCode::F(3) => bytes.extend_from_slice(b"\x1bOR"),
            KeyCode::F(4) => bytes.extend_from_slice(b"\x1bOS"),
            KeyCode::F(5) => bytes.extend_from_slice(b"\x1b[15~"),
            KeyCode::F(6) => bytes.extend_from_slice(b"\x1b[17~"),
            KeyCode::F(7) => bytes.extend_from_slice(b"\x1b[18~"),
            KeyCode::F(8) => bytes.extend_from_slice(b"\x1b[19~"),
            KeyCode::F(9) => bytes.extend_from_slice(b"\x1b[20~"),
            KeyCode::F(10) => bytes.extend_from_slice(b"\x1b[21~"),
            KeyCode::F(11) => bytes.extend_from_slice(b"\x1b[23~"),
            KeyCode::F(12) => bytes.extend_from_slice(b"\x1b[24~"),
            KeyCode::F(_) => return None,
            _ => return None,
        }

        Some(bytes)
    }

    fn cursor_seq(app_cursor_keys: bool, suffix: u8) -> &'static [u8] {
        match (app_cursor_keys, suffix) {
            (true, b'A') => b"\x1bOA",
            (true, b'B') => b"\x1bOB",
            (true, b'C') => b"\x1bOC",
            (true, b'D') => b"\x1bOD",
            (false, b'A') => b"\x1b[A",
            (false, b'B') => b"\x1b[B",
            (false, b'C') => b"\x1b[C",
            (false, b'D') => b"\x1b[D",
            _ => b"",
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn key(code: KeyCode) -> KeyEvent {
            KeyEvent::new(code, KeyModifiers::empty())
        }

        fn modified(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
            KeyEvent::new(code, modifiers)
        }

        #[test]
        fn encodes_text_and_control() {
            assert_eq!(
                encode_key(key(KeyCode::Char('x')), false),
                Some(b"x".to_vec())
            );
            assert_eq!(
                encode_key(modified(KeyCode::Char('c'), KeyModifiers::CONTROL), false),
                Some(vec![3])
            );
            assert_eq!(encode_key(key(KeyCode::Enter), false), Some(vec![b'\r']));
        }

        #[test]
        fn ctrl_q_is_transparent() {
            let event = modified(KeyCode::Char('q'), KeyModifiers::CONTROL);
            assert!(!is_quit(&event));
            assert_eq!(encode_key(event, false), Some(vec![17]));
        }

        #[test]
        fn encodes_navigation() {
            assert_eq!(
                encode_key(key(KeyCode::Up), false),
                Some(b"\x1b[A".to_vec())
            );
            assert_eq!(encode_key(key(KeyCode::Up), true), Some(b"\x1bOA".to_vec()));
            assert_eq!(
                encode_key(key(KeyCode::BackTab), false),
                Some(b"\x1b[Z".to_vec())
            );
            assert_eq!(
                encode_key(key(KeyCode::F(12)), false),
                Some(b"\x1b[24~".to_vec())
            );
        }

        #[test]
        fn alt_prefixes_escape() {
            assert_eq!(
                encode_key(modified(KeyCode::Char('x'), KeyModifiers::ALT), false),
                Some(b"\x1bx".to_vec())
            );
        }
    }
}

pub mod copy_mode {
    use muster_term::{Cell, cells_to_trimmed_string};
    use unicode_width::UnicodeWidthStr;

    #[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
    pub struct Pos {
        pub row: usize,
        pub col: usize,
    }

    #[derive(Clone, Debug)]
    pub struct CopyState {
        pub lines: Vec<Vec<Cell>>,
        pub cursor: Pos,
        pub scroll_top: usize,
        pub selection: Option<Pos>,
        pub search: Option<SearchState>,
        viewport_rows: usize,
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct SearchState {
        pub query: String,
        pub matches: Vec<Pos>,
        pub current: usize,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Move {
        Left,
        Down,
        Up,
        Right,
        WordForward,
        WordBackward,
        ParagraphBackward,
        ParagraphForward,
        LineStart,
        LineEnd,
        Top,
        Bottom,
        PageUp,
        PageDown,
    }

    impl CopyState {
        pub fn new(lines: Vec<Vec<Cell>>, viewport_rows: usize) -> Self {
            let last_row = lines.len().saturating_sub(1);
            let last_col = line_text(&lines, last_row).width();
            let scroll_top = lines.len().saturating_sub(viewport_rows.max(1));
            Self {
                lines,
                cursor: Pos {
                    row: last_row,
                    col: last_col,
                },
                scroll_top,
                selection: None,
                search: None,
                viewport_rows: viewport_rows.max(1),
            }
        }

        pub fn move_cursor(&mut self, movement: Move) {
            self.cursor = match movement {
                Move::Left => Pos {
                    row: self.cursor.row,
                    col: self.cursor.col.saturating_sub(1),
                },
                Move::Down => Pos {
                    row: (self.cursor.row + 1).min(self.max_row()),
                    col: self.cursor.col,
                },
                Move::Up => Pos {
                    row: self.cursor.row.saturating_sub(1),
                    col: self.cursor.col,
                },
                Move::Right => Pos {
                    row: self.cursor.row,
                    col: self.cursor.col + 1,
                },
                Move::WordForward => self.next_word(),
                Move::WordBackward => self.prev_word(),
                Move::ParagraphBackward => self.prev_paragraph(),
                Move::ParagraphForward => self.next_paragraph(),
                Move::LineStart => Pos {
                    row: self.cursor.row,
                    col: 0,
                },
                Move::LineEnd => Pos {
                    row: self.cursor.row,
                    col: self.line_width(self.cursor.row),
                },
                Move::Top => Pos { row: 0, col: 0 },
                Move::Bottom => {
                    let row = self.max_row();
                    Pos {
                        row,
                        col: self.line_width(row),
                    }
                }
                Move::PageUp => Pos {
                    row: self
                        .cursor
                        .row
                        .saturating_sub(self.viewport_rows / 2)
                        .min(self.max_row()),
                    col: self.cursor.col,
                },
                Move::PageDown => Pos {
                    row: (self.cursor.row + self.viewport_rows / 2).min(self.max_row()),
                    col: self.cursor.col,
                },
            };
            self.clamp_cursor();
            self.keep_cursor_visible();
        }

        pub fn toggle_selection(&mut self) {
            self.selection = Some(self.cursor);
        }

        pub fn selected_text(&self) -> Option<String> {
            let anchor = self.selection?;
            Some(extract_range(&self.lines, anchor, self.cursor))
        }

        pub fn search(&mut self, query: &str) -> bool {
            let matches = find_matches(&self.lines, query);
            if matches.is_empty() {
                self.search = Some(SearchState {
                    query: query.to_string(),
                    matches,
                    current: 0,
                });
                return false;
            }
            let current = matches
                .iter()
                .position(|pos| *pos >= self.cursor)
                .unwrap_or(0);
            self.cursor = matches[current];
            self.search = Some(SearchState {
                query: query.to_string(),
                matches,
                current,
            });
            self.keep_cursor_visible();
            true
        }

        pub fn next_match(&mut self) -> bool {
            let Some(search) = &mut self.search else {
                return false;
            };
            if search.matches.is_empty() {
                return false;
            }
            search.current = (search.current + 1) % search.matches.len();
            self.cursor = search.matches[search.current];
            self.keep_cursor_visible();
            true
        }

        pub fn prev_match(&mut self) -> bool {
            let Some(search) = &mut self.search else {
                return false;
            };
            if search.matches.is_empty() {
                return false;
            }
            search.current = (search.current + search.matches.len() - 1) % search.matches.len();
            self.cursor = search.matches[search.current];
            self.keep_cursor_visible();
            true
        }

        pub fn viewport(&self) -> &[Vec<Cell>] {
            let end = (self.scroll_top + self.viewport_rows).min(self.lines.len());
            &self.lines[self.scroll_top..end]
        }

        pub fn selection_bounds(&self) -> Option<(Pos, Pos)> {
            let anchor = self.selection?;
            Some(if anchor <= self.cursor {
                (anchor, self.cursor)
            } else {
                (self.cursor, anchor)
            })
        }

        pub fn line_count(&self) -> usize {
            self.lines.len()
        }

        fn max_row(&self) -> usize {
            self.lines.len().saturating_sub(1)
        }

        fn line_width(&self, row: usize) -> usize {
            line_text(&self.lines, row).width()
        }

        fn clamp_cursor(&mut self) {
            self.cursor.row = self.cursor.row.min(self.max_row());
            self.cursor.col = self.cursor.col.min(self.line_width(self.cursor.row));
        }

        fn keep_cursor_visible(&mut self) {
            if self.cursor.row < self.scroll_top {
                self.scroll_top = self.cursor.row;
            } else if self.cursor.row >= self.scroll_top + self.viewport_rows {
                self.scroll_top = self.cursor.row.saturating_sub(self.viewport_rows - 1);
            }
        }

        fn next_word(&self) -> Pos {
            let text = flatten(&self.lines);
            let mut idx = pos_to_index(&self.lines, self.cursor).saturating_add(1);
            let chars: Vec<char> = text.chars().collect();
            while idx < chars.len() && is_word(chars[idx]) {
                idx += 1;
            }
            while idx < chars.len() && !is_word(chars[idx]) {
                idx += 1;
            }
            index_to_pos(&self.lines, idx.min(chars.len()))
        }

        fn prev_word(&self) -> Pos {
            let text = flatten(&self.lines);
            let chars: Vec<char> = text.chars().collect();
            let mut idx = pos_to_index(&self.lines, self.cursor).saturating_sub(1);
            while idx > 0 && !is_word(chars[idx]) {
                idx -= 1;
            }
            while idx > 0 && is_word(chars[idx.saturating_sub(1)]) {
                idx -= 1;
            }
            index_to_pos(&self.lines, idx)
        }

        fn prev_paragraph(&self) -> Pos {
            let mut row = self.cursor.row.saturating_sub(1);
            while row > 0 && !line_text(&self.lines, row).trim().is_empty() {
                row -= 1;
            }
            while row > 0 && line_text(&self.lines, row).trim().is_empty() {
                row -= 1;
            }
            Pos { row, col: 0 }
        }

        fn next_paragraph(&self) -> Pos {
            let mut row = (self.cursor.row + 1).min(self.max_row());
            while row < self.max_row() && !line_text(&self.lines, row).trim().is_empty() {
                row += 1;
            }
            while row < self.max_row() && line_text(&self.lines, row).trim().is_empty() {
                row += 1;
            }
            Pos { row, col: 0 }
        }
    }

    pub fn extract_range(lines: &[Vec<Cell>], a: Pos, b: Pos) -> String {
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        let mut out = String::new();
        for row in start.row..=end.row.min(lines.len().saturating_sub(1)) {
            if row > start.row {
                out.push('\n');
            }
            let text = line_text(lines, row);
            let from = if row == start.row { start.col } else { 0 };
            let to = if row == end.row {
                end.col
            } else {
                text.width()
            };
            out.push_str(&slice_display_width(&text, from, to));
        }
        out
    }

    pub fn find_matches(lines: &[Vec<Cell>], query: &str) -> Vec<Pos> {
        if query.is_empty() {
            return Vec::new();
        }
        let mut matches = Vec::new();
        for (row, line) in lines.iter().enumerate() {
            let text = cells_to_trimmed_string(line);
            let mut offset = 0;
            while let Some(byte) = text[offset..].find(query) {
                let start = offset + byte;
                matches.push(Pos {
                    row,
                    col: text[..start].width(),
                });
                offset = start + query.len();
            }
        }
        matches
    }

    pub fn line_text(lines: &[Vec<Cell>], row: usize) -> String {
        lines
            .get(row)
            .map_or_else(String::new, |line| cells_to_trimmed_string(line))
    }

    fn flatten(lines: &[Vec<Cell>]) -> String {
        lines
            .iter()
            .map(|line| cells_to_trimmed_string(line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn pos_to_index(lines: &[Vec<Cell>], pos: Pos) -> usize {
        let mut idx = 0;
        for row in 0..pos.row.min(lines.len()) {
            idx += line_text(lines, row).chars().count() + 1;
        }
        idx + display_col_to_char_index(&line_text(lines, pos.row), pos.col)
    }

    fn index_to_pos(lines: &[Vec<Cell>], mut idx: usize) -> Pos {
        for row in 0..lines.len() {
            let text = line_text(lines, row);
            let len = text.chars().count();
            if idx <= len {
                return Pos {
                    row,
                    col: text.chars().take(idx).collect::<String>().width(),
                };
            }
            idx = idx.saturating_sub(len + 1);
        }
        let row = lines.len().saturating_sub(1);
        Pos {
            row,
            col: line_text(lines, row).width(),
        }
    }

    fn display_col_to_char_index(text: &str, col: usize) -> usize {
        let mut width = 0;
        for (idx, ch) in text.chars().enumerate() {
            if width >= col {
                return idx;
            }
            width += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        }
        text.chars().count()
    }

    fn slice_display_width(text: &str, start: usize, end: usize) -> String {
        let mut out = String::new();
        let mut width = 0;
        for ch in text.chars() {
            let ch_width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            let next = width + ch_width;
            if next > start && width < end {
                out.push(ch);
            }
            width = next;
            if width >= end {
                break;
            }
        }
        out
    }

    fn is_word(ch: char) -> bool {
        ch.is_alphanumeric() || ch == '_'
    }
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("pty error: {0}")]
    Pty(String),
    #[error("command timed out")]
    Timeout,
    #[error("protocol error: {0}")]
    Proto(#[from] muster_proto::ProtoError),
    #[error("server disconnected")]
    ServerDisconnected,
    #[error("socket writer lock poisoned")]
    WriterLock,
    #[error("diff error: {0}")]
    Diff(#[from] muster_diff::DiffError),
    #[error("watch error: {0}")]
    Watch(#[from] notify::Error),
}

pub type Result<T> = std::result::Result<T, ClientError>;

pub fn headless_smoke(command: &str) -> Result<String> {
    let mut child = PtyChild::spawn(Some(command), 80, 24)?;
    let mut reader = child.master.try_clone_reader().map_err(map_pty_error)?;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();

    thread::spawn(move || {
        let mut buf = [0_u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut term = TermEmulator::new(80, 24, 10_000);
    let start = Instant::now();
    let mut exited = false;
    let mut reader_done = false;
    while start.elapsed() <= Duration::from_secs(10) {
        if !reader_done {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(bytes) => term.feed(&bytes),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => reader_done = true,
            }
        } else {
            thread::sleep(Duration::from_millis(10));
        }

        while let Ok(bytes) = rx.try_recv() {
            term.feed(&bytes);
        }

        if child.child.try_wait()?.is_some() {
            exited = true;
            break;
        }
    }

    while let Ok(bytes) = rx.try_recv() {
        term.feed(&bytes);
    }

    if !exited {
        let _ = child.child.kill();
        return Err(ClientError::Timeout);
    }

    Ok(term.plain_text())
}

pub fn run_tui(command: Option<&str>) -> Result<()> {
    let _guard = TerminalGuard::enter()?;
    let stdout = io::stdout();
    let backend = CrosstermBackend::new(stdout);
    // Terminal::clear() は Fullscreen でも DSR(ESC[6n)で現在カーソル位置を要求する。
    // muster は DSR に応答しない環境(CI・ネスト PTY・他マルチプレクサ内)でも起動できる
    // 必要があり、alternate screen 直後は初回 draw の全面描画で clear 相当になるため呼ばない。
    let mut terminal = Terminal::new(backend)?;

    let area = terminal.size()?;
    let mut child = PtyChild::spawn(command, area.width, area.height)?;
    let mut writer = child.master.take_writer().map_err(map_pty_error)?;
    let mut term = TermEmulator::new(area.width, area.height, 10_000);

    let (tx, rx) = mpsc::channel::<Event>();
    spawn_pty_reader(
        child.master.try_clone_reader().map_err(map_pty_error)?,
        tx.clone(),
    );
    spawn_input_reader(tx.clone());

    draw(&mut terminal, &term.snapshot())?;

    let mut dirty = false;
    let mut running = true;
    while running {
        match rx.recv_timeout(Duration::from_millis(16)) {
            Ok(Event::PtyOutput(bytes)) => {
                term.feed(&bytes);
                dirty = true;
            }
            Ok(Event::Input(CrosstermEvent::Key(key))) => {
                if input::is_quit(&key) {
                    running = false;
                } else if let Some(bytes) = input::encode_key(key, term.app_cursor_keys()) {
                    writer.write_all(&bytes)?;
                    writer.flush()?;
                }
            }
            Ok(Event::Input(CrosstermEvent::Resize(cols, rows))) => {
                resize(&mut child, &mut term, cols, rows)?;
                dirty = true;
            }
            Ok(Event::Input(_)) => {}
            Ok(Event::PtyExit) => running = false,
            Ok(Event::SocketClosed(_)) => {}
            Ok(Event::Server(_)) => {}
            Ok(Event::DiffInvalidated) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => running = false,
        }

        while let Ok(event) = rx.try_recv() {
            match event {
                Event::PtyOutput(bytes) => {
                    term.feed(&bytes);
                    dirty = true;
                }
                Event::Input(CrosstermEvent::Key(key)) => {
                    if input::is_quit(&key) {
                        running = false;
                    } else if let Some(bytes) = input::encode_key(key, term.app_cursor_keys()) {
                        writer.write_all(&bytes)?;
                        writer.flush()?;
                    }
                }
                Event::Input(CrosstermEvent::Resize(cols, rows)) => {
                    resize(&mut child, &mut term, cols, rows)?;
                    dirty = true;
                }
                Event::Input(_) => {}
                Event::PtyExit => running = false,
                Event::SocketClosed(_) => {}
                Event::Server(_) => {}
                Event::DiffInvalidated => {}
            }
        }

        if child.child.try_wait()?.is_some() {
            running = false;
        }

        if dirty {
            draw(&mut terminal, &term.snapshot())?;
            dirty = false;
        }
    }

    Ok(())
}

pub fn run_attached_tui(socket_path: &Path) -> Result<()> {
    let guard = TerminalGuard::enter()?;
    let stdout = io::stdout();
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let area = terminal.size()?;

    let stream = UnixStream::connect(socket_path)?;
    let reader = stream.try_clone()?;
    let writer = Arc::new(Mutex::new(stream));
    send_request(
        &writer,
        &Request::Attach {
            cols: pane_cols_for(area.width, false),
            rows: pane_rows_for(area.height),
        },
    )?;

    let (tx, rx) = mpsc::channel::<Event>();
    spawn_socket_reader(reader, tx.clone());
    spawn_input_reader(tx.clone());

    let loaded_config = muster_keys::load_config();
    for warning in &loaded_config.warnings {
        tracing::warn!(
            entry = warning.entry.as_deref().unwrap_or("<config>"),
            message = %warning.message,
            "key config warning"
        );
    }
    let bind_table = loaded_config.table;
    let mut view = ClientView::default();
    let mut runtime = ClientRuntime {
        bind_table,
        mode: UiMode::Normal,
        running: true,
        dirty: true,
        disconnect_reason: None,
        status_message: None,
        pending_clipboard: None,
        pending_notifications: Vec::new(),
        sidebar_visible: false,
        term_cols: area.width,
        term_rows: area.height,
        diff_reload_at: None,
        event_tx: tx.clone(),
    };

    while runtime.running {
        match rx.recv_timeout(Duration::from_millis(16)) {
            Ok(event) => {
                handle_client_event(event, &writer, &mut view, &mut runtime)?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => runtime.running = false,
        }

        // 終了決定後(ServerShutdown 受信等)は残イベントを処理しない。
        // 後続の SocketClosed が disconnect_reason を上書きするのを防ぐ。
        while runtime.running {
            match rx.try_recv() {
                Ok(event) => handle_client_event(event, &writer, &mut view, &mut runtime)?,
                Err(_) => break,
            }
        }

        if update_prefix_hint(&mut runtime.mode, runtime.bind_table.prefix_timeout_ms()) {
            runtime.dirty = true;
        }
        if let Some(deadline) = runtime.diff_reload_at
            && Instant::now() >= deadline
        {
            runtime.diff_reload_at = None;
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.refresh();
                runtime.dirty = true;
            }
        }

        if runtime.dirty {
            draw_client_view(
                &mut terminal,
                &view,
                &runtime.mode,
                &runtime.bind_table,
                runtime.status_message.as_deref(),
                runtime.sidebar_visible,
            )?;
            runtime.dirty = false;
        }
        if let Some(text) = runtime.pending_clipboard.take() {
            write_clipboard_outputs(&text);
        }
        for notification in runtime.pending_notifications.drain(..) {
            write_notification_output(&notification);
        }
    }

    drop(guard);
    if let Some(reason) = runtime.disconnect_reason {
        let _ = writeln!(io::stderr(), "{reason}");
    }

    Ok(())
}

pub fn run_diff_tui(rev: Option<&str>) -> Result<()> {
    let _guard = TerminalGuard::enter()?;
    let stdout = io::stdout();
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let cwd = std::env::current_dir()?;
    let target = rev.map_or(DiffTarget::WorkingTree, |rev| {
        DiffTarget::Rev(rev.to_string())
    });
    let (tx, rx) = mpsc::channel::<Event>();
    spawn_input_reader(tx.clone());
    let mut state = DiffState::open(cwd, target)?;
    let mut dirty = true;
    let mut reload_at = None::<Instant>;
    let mut running = true;
    while running {
        match rx.recv_timeout(Duration::from_millis(16)) {
            Ok(Event::Input(CrosstermEvent::Key(key))) => {
                handle_standalone_diff_key(key, &mut state, &mut running, tx.clone())?;
                dirty = true;
            }
            Ok(Event::Input(CrosstermEvent::Resize(_, _))) => dirty = true,
            Ok(Event::DiffInvalidated) => {
                reload_at = Some(Instant::now() + Duration::from_millis(300));
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => running = false,
        }
        while let Ok(event) = rx.try_recv() {
            match event {
                Event::Input(CrosstermEvent::Key(key)) => {
                    handle_standalone_diff_key(key, &mut state, &mut running, tx.clone())?;
                    dirty = true;
                }
                Event::Input(CrosstermEvent::Resize(_, _)) => dirty = true,
                Event::DiffInvalidated => {
                    reload_at = Some(Instant::now() + Duration::from_millis(300));
                }
                _ => {}
            }
        }
        if let Some(deadline) = reload_at
            && Instant::now() >= deadline
        {
            reload_at = None;
            state.refresh();
            dirty = true;
        }
        if dirty {
            terminal.draw(|frame| {
                let area = frame.area();
                let theme = Theme::detect();
                render_diff_overlay(frame.buffer_mut(), area, &state, &theme);
            })?;
            dirty = false;
        }
    }
    Ok(())
}

enum Event {
    Input(CrosstermEvent),
    PtyOutput(Vec<u8>),
    PtyExit,
    SocketClosed(String),
    Server(ServerMsg),
    DiffInvalidated,
}

fn spawn_pty_reader(mut reader: Box<dyn Read + Send>, tx: mpsc::Sender<Event>) {
    thread::spawn(move || {
        let mut buf = [0_u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(Event::PtyExit);
                    break;
                }
                Ok(n) => {
                    if tx.send(Event::PtyOutput(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

fn spawn_input_reader(tx: mpsc::Sender<Event>) {
    thread::spawn(move || {
        loop {
            match event::read() {
                Ok(event) => {
                    if tx.send(Event::Input(event)).is_err() {
                        break;
                    }
                }
                Err(_) => {
                    let _ = tx.send(Event::PtyExit);
                    break;
                }
            }
        }
    });
}

fn spawn_socket_reader(reader: UnixStream, tx: mpsc::Sender<Event>) {
    thread::spawn(move || {
        let reader = BufReader::new(reader);
        for line in reader.lines() {
            match line {
                Ok(line) => match server_msg_from_line(&line) {
                    Ok(message) => {
                        if tx.send(Event::Server(message)).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = tx.send(Event::SocketClosed(format!(
                            "muster: invalid server message: {error}"
                        )));
                        break;
                    }
                },
                Err(_) => {
                    let _ = tx.send(Event::SocketClosed(
                        "muster: server disconnected or another client attached".to_string(),
                    ));
                    break;
                }
            }
        }
        let _ = tx.send(Event::SocketClosed(
            "muster: server disconnected or another client attached".to_string(),
        ));
    });
}

#[derive(Default)]
struct ClientView {
    session: String,
    layout: Option<LayoutView>,
    panes: HashMap<PaneId, PaneMirror>,
}

struct PaneMirror {
    term: TermEmulator,
    snapshot: Option<GridSnapshot>,
}

enum UiMode {
    Normal,
    PrefixPending {
        since: Instant,
        show_hints: bool,
    },
    Copy(copy_mode::CopyState),
    CopySearch {
        state: copy_mode::CopyState,
        query: String,
    },
    Resize,
    Diff(Box<DiffState>),
}

struct DiffState {
    engine: DiffEngine,
    target: DiffTarget,
    files: Vec<FileDiff>,
    selected_file: usize,
    selected_hunk: usize,
    scroll: usize,
    focus: DiffFocus,
    view_mode: ViewMode,
    cwd: PathBuf,
    status: Option<String>,
    confirm_discard: bool,
    watcher: Option<RecommendedWatcher>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DiffFocus {
    Files,
    Body,
}

impl DiffState {
    fn open(cwd: PathBuf, target: DiffTarget) -> Result<Self> {
        let engine = DiffEngine::open(&cwd)?;
        let mut state = Self {
            engine,
            target,
            files: Vec::new(),
            selected_file: 0,
            selected_hunk: 0,
            scroll: 0,
            focus: DiffFocus::Body,
            view_mode: ViewMode::Auto,
            cwd,
            status: None,
            confirm_discard: false,
            watcher: None,
        };
        state.refresh();
        Ok(state)
    }

    fn refresh(&mut self) {
        match self.engine.diff(&self.target) {
            Ok(files) => {
                self.files = files;
                muster_diff::clamp_selection(
                    &mut self.selected_file,
                    &mut self.selected_hunk,
                    &self.files,
                );
                self.status = Some(format!(
                    "{} files, {} hunks",
                    self.files.len(),
                    hunk_count(&self.files)
                ));
            }
            Err(error) => {
                self.files.clear();
                self.status = Some(error.to_string());
            }
        }
        self.scroll = 0;
    }

    fn current_file(&self) -> Option<&FileDiff> {
        self.files.get(self.selected_file)
    }

    fn selected_path(&self) -> Option<String> {
        self.current_file().map(|file| file.path.clone())
    }

    fn scroll_down(&mut self) {
        self.scroll = self.scroll.saturating_add(1);
    }

    fn scroll_up(&mut self) {
        self.scroll = self.scroll.saturating_sub(1);
    }

    fn next_file(&mut self) {
        if !self.files.is_empty() {
            self.selected_file = (self.selected_file + 1).min(self.files.len() - 1);
            self.selected_hunk = 0;
            self.scroll = 0;
        }
    }

    fn prev_file(&mut self) {
        self.selected_file = self.selected_file.saturating_sub(1);
        self.selected_hunk = 0;
        self.scroll = 0;
    }

    fn next_hunk(&mut self) {
        let offsets = file_hunk_offsets(&self.files);
        if offsets.is_empty() {
            return;
        }
        let current = offsets
            .iter()
            .position(|entry| *entry == (self.selected_file, self.selected_hunk))
            .unwrap_or(0);
        let (file, hunk) = offsets[(current + 1).min(offsets.len() - 1)];
        self.selected_file = file;
        self.selected_hunk = hunk;
        self.scroll = 0;
    }

    fn prev_hunk(&mut self) {
        let offsets = file_hunk_offsets(&self.files);
        if offsets.is_empty() {
            return;
        }
        let current = offsets
            .iter()
            .position(|entry| *entry == (self.selected_file, self.selected_hunk))
            .unwrap_or(0);
        let (file, hunk) = offsets[current.saturating_sub(1)];
        self.selected_file = file;
        self.selected_hunk = hunk;
        self.scroll = 0;
    }

    fn stage_toggle(&mut self) {
        let Some(path) = self.selected_path() else {
            return;
        };
        let result = match self.target {
            DiffTarget::Staged => self.engine.unstage_hunk(&path, self.selected_hunk),
            _ => self.engine.stage_hunk(&path, self.selected_hunk),
        };
        self.status = Some(match result {
            Ok(()) => {
                self.refresh();
                if matches!(self.target, DiffTarget::Staged) {
                    "unstaged hunk".to_string()
                } else {
                    "staged hunk".to_string()
                }
            }
            Err(error) => error.to_string(),
        });
    }

    fn discard_selected(&mut self) {
        let Some(path) = self.selected_path() else {
            return;
        };
        self.status = Some(match self.engine.discard_hunk(&path, self.selected_hunk) {
            Ok(()) => {
                self.confirm_discard = false;
                self.refresh();
                "discarded hunk".to_string()
            }
            Err(error) => error.to_string(),
        });
    }

    fn toggle_watch(&mut self, tx: mpsc::Sender<Event>) -> Result<()> {
        if self.watcher.take().is_some() {
            self.status = Some("watch off".to_string());
            return Ok(());
        }
        let watch_root = self.cwd.clone();
        let send_tx = tx.clone();
        let mut watcher = notify::recommended_watcher(move |_| {
            let _ = send_tx.send(Event::DiffInvalidated);
        })?;
        watcher.watch(&watch_root, RecursiveMode::Recursive)?;
        let index = watch_root.join(".git").join("index");
        if index.exists() {
            let _ = watcher.watch(&index, RecursiveMode::NonRecursive);
        }
        self.watcher = Some(watcher);
        self.status = Some("watch on".to_string());
        Ok(())
    }
}

struct ClientRuntime {
    bind_table: BindTable,
    mode: UiMode,
    running: bool,
    dirty: bool,
    disconnect_reason: Option<String>,
    status_message: Option<String>,
    pending_clipboard: Option<String>,
    pending_notifications: Vec<NotificationOutput>,
    /// Client-local sidebar visibility (toggled by `prefix b`); never sent
    /// to the server, only used to compute how many columns to reserve.
    sidebar_visible: bool,
    /// Most recently observed raw terminal size, used to recompute the
    /// pane area cols to request from the server when the sidebar is
    /// toggled or the terminal is resized.
    term_cols: u16,
    term_rows: u16,
    diff_reload_at: Option<Instant>,
    event_tx: mpsc::Sender<Event>,
}

struct NotificationOutput {
    backend: NotifyBackend,
    body: String,
}

impl UiMode {
    fn label(&self) -> &'static str {
        match self {
            Self::Normal | Self::PrefixPending { .. } => "NORMAL",
            Self::Copy(_) | Self::CopySearch { .. } => "COPY",
            Self::Resize => "RESIZE",
            Self::Diff(_) => "DIFF",
        }
    }

    fn key_mode(&self) -> KeyMode {
        match self {
            Self::Normal | Self::PrefixPending { .. } => KeyMode::Normal,
            Self::Copy(_) | Self::CopySearch { .. } => KeyMode::Copy,
            Self::Resize => KeyMode::Resize,
            Self::Diff(_) => KeyMode::Diff,
        }
    }

    fn prefix_pending(&self) -> bool {
        matches!(self, Self::PrefixPending { .. })
    }
}

impl ClientView {
    fn apply_snapshots(&mut self, snapshots: Vec<PaneSnapshot>) {
        for pane_snapshot in snapshots {
            self.panes.insert(
                pane_snapshot.pane,
                PaneMirror {
                    term: term_from_snapshot(&pane_snapshot),
                    snapshot: Some(pane_snapshot.snapshot),
                },
            );
        }
    }

    fn focused_pane(&self) -> Option<PaneId> {
        self.layout.as_ref().map(|layout| layout.focused)
    }

    fn focused_app_cursor_keys(&self) -> bool {
        self.focused_pane()
            .and_then(|pane| self.panes.get(&pane))
            .is_some_and(|mirror| mirror.term.app_cursor_keys())
    }

    fn focused_copy_lines(&self) -> Option<Vec<Vec<Cell>>> {
        self.focused_pane()
            .and_then(|pane| self.panes.get(&pane))
            .map(|mirror| {
                mirror
                    .snapshot
                    .as_ref()
                    .map_or_else(|| mirror.term.snapshot_lines(), snapshot_to_lines)
            })
    }

    fn focused_cwd(&self) -> Option<PathBuf> {
        let layout = self.layout.as_ref()?;
        layout
            .panes
            .iter()
            .find(|pane| pane.focused)
            .and_then(|pane| pane.cwd.as_ref())
            .map(PathBuf::from)
    }
}

fn handle_key_event(
    key: KeyEvent,
    writer: &Arc<Mutex<UnixStream>>,
    view: &mut ClientView,
    runtime: &mut ClientRuntime,
) -> Result<()> {
    if matches!(runtime.mode, UiMode::CopySearch { .. }) {
        return handle_copy_search_key(key, &mut runtime.mode, &mut runtime.status_message);
    }
    if let UiMode::Diff(state) = &mut runtime.mode
        && state.confirm_discard
    {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                state.discard_selected();
                return Ok(());
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                state.confirm_discard = false;
                state.status = Some("discard cancelled".to_string());
                return Ok(());
            }
            _ => {}
        }
    }

    let Some(chord) = key_event_to_chord(&key) else {
        if let UiMode::Normal = runtime.mode
            && let Some(bytes) = input::encode_key(key, view.focused_app_cursor_keys())
        {
            send_focused_input(writer, view, bytes)?;
        }
        return Ok(());
    };

    if matches!(runtime.mode, UiMode::Normal) && chord == runtime.bind_table.prefix() {
        runtime.mode = UiMode::PrefixPending {
            since: Instant::now(),
            show_hints: false,
        };
        return Ok(());
    }

    let action = runtime
        .bind_table
        .resolve(
            runtime.mode.key_mode(),
            runtime.mode.prefix_pending(),
            &chord,
        )
        .cloned();

    match runtime.mode {
        UiMode::PrefixPending { .. } => {
            runtime.mode = UiMode::Normal;
            if let Some(action) = action {
                execute_action(action, writer, view, runtime)?;
            }
        }
        UiMode::Normal => {
            if let Some(action) = action {
                execute_action(action, writer, view, runtime)?;
            } else if let Some(bytes) = input::encode_key(key, view.focused_app_cursor_keys()) {
                send_focused_input(writer, view, bytes)?;
            }
        }
        UiMode::Copy(_) | UiMode::Resize | UiMode::Diff(_) => {
            if let Some(action) = action {
                execute_action(action, writer, view, runtime)?;
            }
        }
        UiMode::CopySearch { .. } => {}
    }
    Ok(())
}

fn execute_action(
    action: KeyAction,
    writer: &Arc<Mutex<UnixStream>>,
    view: &mut ClientView,
    runtime: &mut ClientRuntime,
) -> Result<()> {
    match action {
        KeyAction::SplitH => send_client_action(writer, ClientAction::SplitH)?,
        KeyAction::SplitV => send_client_action(writer, ClientAction::SplitV)?,
        KeyAction::ClosePane => send_client_action(writer, ClientAction::ClosePane)?,
        KeyAction::ZoomToggle => send_client_action(writer, ClientAction::ZoomToggle)?,
        KeyAction::FocusPane(dir) => {
            send_client_action(
                writer,
                ClientAction::FocusDir {
                    dir: focus_dir(dir),
                },
            )?;
        }
        KeyAction::NewTab => send_client_action(writer, ClientAction::NewTab)?,
        KeyAction::NextTab => send_client_action(writer, ClientAction::NextTab)?,
        KeyAction::PrevTab => send_client_action(writer, ClientAction::PrevTab)?,
        KeyAction::Detach => {
            send_client_action(writer, ClientAction::Detach)?;
            runtime.running = false;
        }
        KeyAction::KillServer => send_client_action(writer, ClientAction::KillServer)?,
        KeyAction::EnterCopyMode => {
            if let Some(lines) = view.focused_copy_lines() {
                let rows = view
                    .layout
                    .as_ref()
                    .and_then(|layout| layout.panes.iter().find(|pane| pane.focused))
                    .map_or(24, |pane| {
                        usize::from(pane.rect.height.saturating_sub(2).max(1))
                    });
                runtime.mode = UiMode::Copy(copy_mode::CopyState::new(lines, rows));
            }
        }
        KeyAction::EnterResizeMode => runtime.mode = UiMode::Resize,
        KeyAction::OpenDiffView => {
            open_diff_mode(view, runtime, DiffTarget::WorkingTree);
        }
        KeyAction::OpenDiffViewStaged => {
            open_diff_mode(view, runtime, DiffTarget::Staged);
        }
        KeyAction::Resize(dir, delta_percent) => {
            send_client_action(
                writer,
                ClientAction::ResizeSplit {
                    dir: focus_dir(dir),
                    delta_percent,
                },
            )?;
        }
        KeyAction::SendPrefix => {
            if let Some(bytes) =
                encode_chord_for_pty(runtime.bind_table.prefix(), view.focused_app_cursor_keys())
            {
                send_focused_input(writer, view, bytes)?;
            }
        }
        KeyAction::ShowKeyHints => {
            runtime.mode = UiMode::PrefixPending {
                since: Instant::now()
                    - Duration::from_millis(runtime.bind_table.prefix_timeout_ms()),
                show_hints: true,
            };
        }
        KeyAction::CopyMoveLeft => copy_move(&mut runtime.mode, copy_mode::Move::Left),
        KeyAction::CopyMoveRight => copy_move(&mut runtime.mode, copy_mode::Move::Right),
        KeyAction::CopyMoveUp => copy_move(&mut runtime.mode, copy_mode::Move::Up),
        KeyAction::CopyMoveDown => copy_move(&mut runtime.mode, copy_mode::Move::Down),
        KeyAction::CopyWordForward => copy_move(&mut runtime.mode, copy_mode::Move::WordForward),
        KeyAction::CopyWordBack => copy_move(&mut runtime.mode, copy_mode::Move::WordBackward),
        KeyAction::CopyParagraphPrev => {
            copy_move(&mut runtime.mode, copy_mode::Move::ParagraphBackward);
        }
        KeyAction::CopyParagraphNext => {
            copy_move(&mut runtime.mode, copy_mode::Move::ParagraphForward);
        }
        KeyAction::CopyLineStart => copy_move(&mut runtime.mode, copy_mode::Move::LineStart),
        KeyAction::CopyLineEnd => copy_move(&mut runtime.mode, copy_mode::Move::LineEnd),
        KeyAction::CopyTop => copy_move(&mut runtime.mode, copy_mode::Move::Top),
        KeyAction::CopyBottom => copy_move(&mut runtime.mode, copy_mode::Move::Bottom),
        KeyAction::CopyPageUp => copy_move(&mut runtime.mode, copy_mode::Move::PageUp),
        KeyAction::CopyPageDown => copy_move(&mut runtime.mode, copy_mode::Move::PageDown),
        KeyAction::CopyStartSelection => {
            if let UiMode::Copy(state) = &mut runtime.mode {
                state.toggle_selection();
            }
        }
        KeyAction::CopySearch => {
            if let UiMode::Copy(state) = std::mem::replace(&mut runtime.mode, UiMode::Normal) {
                runtime.mode = UiMode::CopySearch {
                    state,
                    query: String::new(),
                };
            }
        }
        KeyAction::CopySearchNext => {
            if let UiMode::Copy(state) = &mut runtime.mode {
                state.next_match();
            }
        }
        KeyAction::CopySearchPrev => {
            if let UiMode::Copy(state) = &mut runtime.mode {
                state.prev_match();
            }
        }
        KeyAction::CopySelection => {
            if let UiMode::Copy(state) = &runtime.mode
                && let Some(text) = state.selected_text()
            {
                runtime.pending_clipboard = Some(text);
            }
            runtime.mode = UiMode::Normal;
        }
        KeyAction::ExitMode => runtime.mode = UiMode::Normal,
        KeyAction::JumpNextDone => send_client_action(writer, ClientAction::JumpNextDone)?,
        KeyAction::JumpNextBlocked => send_client_action(writer, ClientAction::JumpNextBlocked)?,
        KeyAction::JumpBack => send_client_action(writer, ClientAction::JumpBack)?,
        KeyAction::ToggleSidebar => {
            // Client-local only: never sent to the server. Toggling changes
            // how many columns we reserve for the sidebar, so the pane area
            // resize request to the server must be recomputed immediately.
            runtime.sidebar_visible = !runtime.sidebar_visible;
            let pane_cols = pane_cols_for(runtime.term_cols, runtime.sidebar_visible);
            send_request(
                writer,
                &Request::Resize {
                    cols: pane_cols,
                    rows: pane_rows_for(runtime.term_rows),
                },
            )?;
        }
        KeyAction::DiffScrollDown => {
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.scroll_down();
            }
        }
        KeyAction::DiffScrollUp => {
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.scroll_up();
            }
        }
        KeyAction::DiffNextHunk => {
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.next_hunk();
            }
        }
        KeyAction::DiffPrevHunk => {
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.prev_hunk();
            }
        }
        KeyAction::DiffNextFile => {
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.next_file();
            }
        }
        KeyAction::DiffPrevFile => {
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.prev_file();
            }
        }
        KeyAction::DiffToggleFocus => {
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.focus = match state.focus {
                    DiffFocus::Files => DiffFocus::Body,
                    DiffFocus::Body => DiffFocus::Files,
                };
            }
        }
        KeyAction::DiffStageHunk => {
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.stage_toggle();
            }
        }
        KeyAction::DiffDiscardHunk => {
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.confirm_discard = true;
                state.status = Some("discard hunk? y/n".to_string());
            }
        }
        KeyAction::DiffToggleView => {
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.view_mode = state.view_mode.next();
            }
        }
        KeyAction::DiffToggleWatch => {
            if let UiMode::Diff(state) = &mut runtime.mode
                && let Err(error) = state.toggle_watch(runtime.event_tx.clone())
            {
                state.status = Some(error.to_string());
            }
        }
        KeyAction::DiffConfirmYes => {
            if let UiMode::Diff(state) = &mut runtime.mode
                && state.confirm_discard
            {
                state.discard_selected();
            }
        }
        KeyAction::DiffConfirmNo => {
            if let UiMode::Diff(state) = &mut runtime.mode {
                state.confirm_discard = false;
            }
        }
        other => {
            runtime.status_message = Some(format!("{} is not implemented", other.name()));
        }
    }
    Ok(())
}

/// Sidebar width for a given raw terminal width: 30 cols (UI2 fixed width)
/// at width >= 100, 20 cols at width in [80, 100), hidden entirely below 80
/// regardless of the user's toggle state.
fn sidebar_width_for(term_cols: u16) -> u16 {
    if term_cols < 80 {
        0
    } else if term_cols < 100 {
        20
    } else {
        30
    }
}

/// Sidebar width actually reserved on screen: 0 when toggled off, otherwise
/// [`sidebar_width_for`].
fn effective_sidebar_width(term_cols: u16, visible: bool) -> u16 {
    if visible {
        sidebar_width_for(term_cols)
    } else {
        0
    }
}

/// Columns to request from the server for the pane area, after reserving
/// space for the sidebar (if visible).
fn pane_cols_for(term_cols: u16, sidebar_visible: bool) -> u16 {
    term_cols.saturating_sub(effective_sidebar_width(term_cols, sidebar_visible))
}

/// Rows to request from the server for the pane area, after reserving the
/// top tab strip and bottom status bar (1 row each).
fn pane_rows_for(term_rows: u16) -> u16 {
    term_rows.saturating_sub(2).max(1)
}

fn open_diff_mode(view: &ClientView, runtime: &mut ClientRuntime, target: DiffTarget) {
    let Some(cwd) = view.focused_cwd() else {
        runtime.status_message = Some("cwd unknown for focused pane".to_string());
        return;
    };
    match DiffState::open(cwd, target) {
        Ok(state) => {
            runtime.status_message = None;
            runtime.mode = UiMode::Diff(Box::new(state));
        }
        Err(error) => {
            runtime.status_message = Some(error.to_string());
        }
    }
}

fn handle_standalone_diff_key(
    key: KeyEvent,
    state: &mut DiffState,
    running: &mut bool,
    tx: mpsc::Sender<Event>,
) -> Result<()> {
    if state.confirm_discard {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => state.discard_selected(),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                state.confirm_discard = false;
                state.status = Some("discard cancelled".to_string());
            }
            _ => {}
        }
        return Ok(());
    }
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => *running = false,
        KeyCode::Char('j') => state.scroll_down(),
        KeyCode::Char('k') => state.scroll_up(),
        KeyCode::Char('n') => state.next_hunk(),
        KeyCode::Char('p') => state.prev_hunk(),
        KeyCode::Char('J') => state.next_file(),
        KeyCode::Char('K') => state.prev_file(),
        KeyCode::Tab => {
            state.focus = match state.focus {
                DiffFocus::Files => DiffFocus::Body,
                DiffFocus::Body => DiffFocus::Files,
            };
        }
        KeyCode::Char('s') => state.stage_toggle(),
        KeyCode::Char('x') => {
            state.confirm_discard = true;
            state.status = Some("discard hunk? y/n".to_string());
        }
        KeyCode::Char('v') => state.view_mode = state.view_mode.next(),
        KeyCode::Char('w') => state.toggle_watch(tx)?,
        _ => {}
    }
    Ok(())
}

fn copy_move(mode: &mut UiMode, movement: copy_mode::Move) {
    if let UiMode::Copy(state) = mode {
        state.move_cursor(movement);
    }
}

fn handle_copy_search_key(
    key: KeyEvent,
    mode: &mut UiMode,
    status_message: &mut Option<String>,
) -> Result<()> {
    let UiMode::CopySearch { state, query } = mode else {
        return Ok(());
    };
    match key.code {
        KeyCode::Enter => {
            let mut state = state.clone();
            if !state.search(query) {
                *status_message = Some(format!("/{query}: not found"));
            }
            *mode = UiMode::Copy(state);
        }
        KeyCode::Esc => {
            let state = state.clone();
            *mode = UiMode::Copy(state);
        }
        KeyCode::Backspace => {
            query.pop();
        }
        KeyCode::Char(ch) if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT => {
            query.push(ch);
        }
        _ => {}
    }
    Ok(())
}

fn send_client_action(writer: &Arc<Mutex<UnixStream>>, action: ClientAction) -> Result<()> {
    send_request(writer, &Request::Action { action })
}

fn focus_dir(dir: KeyDirection) -> FocusDir {
    match dir {
        KeyDirection::Left => FocusDir::Left,
        KeyDirection::Right => FocusDir::Right,
        KeyDirection::Up => FocusDir::Up,
        KeyDirection::Down => FocusDir::Down,
    }
}

fn handle_client_event(
    event: Event,
    writer: &Arc<Mutex<UnixStream>>,
    view: &mut ClientView,
    runtime: &mut ClientRuntime,
) -> Result<()> {
    match event {
        Event::Server(message) => {
            match message {
                ServerMsg::AttachOk {
                    session,
                    layout,
                    snapshots,
                } => {
                    view.session = session;
                    view.layout = Some(layout);
                    view.apply_snapshots(snapshots);
                }
                ServerMsg::Output { pane, bytes_b64 } => {
                    let bytes = decode_bytes(&bytes_b64)?;
                    if let Some(mirror) = view.panes.get_mut(&pane) {
                        mirror.term.feed(&bytes);
                        mirror.snapshot = None;
                    }
                }
                ServerMsg::LayoutChanged {
                    layout,
                    new_snapshots,
                } => {
                    view.layout = Some(layout);
                    view.apply_snapshots(new_snapshots);
                }
                ServerMsg::PaneExited { pane } => {
                    view.panes.remove(&pane);
                }
                ServerMsg::ServerShutdown => {
                    runtime.disconnect_reason = None;
                    runtime.running = false;
                }
                ServerMsg::ClientDetached { reason } => {
                    runtime.disconnect_reason = Some(format!("muster: {reason}"));
                    runtime.running = false;
                }
                ServerMsg::AgentStateChanged { .. } => {
                    // The server always follows this with a LayoutChanged
                    // carrying the refreshed agent info; nothing to apply
                    // here beyond a redraw.
                }
                ServerMsg::Notify { body, backend, .. } => {
                    runtime
                        .pending_notifications
                        .push(NotificationOutput { backend, body });
                }
            }
            runtime.dirty = true;
        }
        Event::Input(CrosstermEvent::Key(key)) => {
            handle_key_event(key, writer, view, runtime)?;
            runtime.dirty = true;
        }
        Event::Input(CrosstermEvent::Resize(cols, rows)) => {
            runtime.term_cols = cols;
            runtime.term_rows = rows;
            let pane_cols = pane_cols_for(cols, runtime.sidebar_visible);
            send_request(
                writer,
                &Request::Resize {
                    cols: pane_cols,
                    rows: pane_rows_for(rows),
                },
            )?;
            runtime.dirty = true;
        }
        Event::Input(_) => {}
        Event::PtyOutput(_) => {}
        Event::PtyExit => runtime.running = false,
        Event::SocketClosed(reason) => {
            runtime.disconnect_reason = Some(reason);
            runtime.running = false;
        }
        Event::DiffInvalidated => {
            runtime.diff_reload_at = Some(Instant::now() + Duration::from_millis(300));
        }
    }
    Ok(())
}

fn send_focused_input(
    writer: &Arc<Mutex<UnixStream>>,
    view: &ClientView,
    bytes: Vec<u8>,
) -> Result<()> {
    if let Some(pane) = view.focused_pane() {
        send_request(
            writer,
            &Request::Input {
                pane,
                bytes_b64: encode_bytes(&bytes),
            },
        )?;
    }
    Ok(())
}

fn send_request(writer: &Arc<Mutex<UnixStream>>, request: &Request) -> Result<()> {
    let line = to_line(request)?;
    let mut guard = writer.lock().map_err(|_| ClientError::WriterLock)?;
    guard.write_all(line.as_bytes())?;
    guard.flush()?;
    Ok(())
}

fn key_event_to_chord(key: &KeyEvent) -> Option<KeyChord> {
    let mut mods = Mods {
        ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
        alt: key.modifiers.contains(KeyModifiers::ALT),
        shift: key.modifiers.contains(KeyModifiers::SHIFT),
    };
    let chord_key = match key.code {
        KeyCode::Char(' ') => Key::Space,
        KeyCode::Char(ch) => {
            if mods.shift {
                mods.shift = false;
            }
            Key::Char(ch)
        }
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Tab | KeyCode::BackTab => Key::Tab,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::F(n) => Key::F(n),
        _ => return None,
    };
    Some(KeyChord {
        prefix: false,
        mods,
        key: chord_key,
    })
}

fn encode_chord_for_pty(chord: KeyChord, app_cursor_keys: bool) -> Option<Vec<u8>> {
    let modifiers = key_modifiers(chord.mods);
    let code = match chord.key {
        Key::Char(ch) => KeyCode::Char(ch),
        Key::F(n) => KeyCode::F(n),
        Key::Enter => KeyCode::Enter,
        Key::Esc => KeyCode::Esc,
        Key::Tab => KeyCode::Tab,
        Key::Backspace => KeyCode::Backspace,
        Key::Space => KeyCode::Char(' '),
        Key::Up => KeyCode::Up,
        Key::Down => KeyCode::Down,
        Key::Left => KeyCode::Left,
        Key::Right => KeyCode::Right,
        Key::Home => KeyCode::Home,
        Key::End => KeyCode::End,
        Key::PageUp => KeyCode::PageUp,
        Key::PageDown => KeyCode::PageDown,
    };
    input::encode_key(KeyEvent::new(code, modifiers), app_cursor_keys)
}

fn key_modifiers(mods: Mods) -> KeyModifiers {
    let mut out = KeyModifiers::empty();
    if mods.ctrl {
        out |= KeyModifiers::CONTROL;
    }
    if mods.alt {
        out |= KeyModifiers::ALT;
    }
    if mods.shift {
        out |= KeyModifiers::SHIFT;
    }
    out
}

fn update_prefix_hint(mode: &mut UiMode, timeout_ms: u64) -> bool {
    if let UiMode::PrefixPending { since, show_hints } = mode
        && !*show_hints
        && since.elapsed() >= Duration::from_millis(timeout_ms)
    {
        *show_hints = true;
        return true;
    }
    false
}

fn write_clipboard_outputs(text: &str) {
    // Intentional TUI raw write: OSC 52 must target the host terminal after draw flush.
    let osc52 = format!("\x1b]52;c;{}\x07", STANDARD.encode(text.as_bytes()));
    let mut stdout = io::stdout();
    let _ = stdout.write_all(osc52.as_bytes());
    let _ = stdout.flush();
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text.to_string())) {
        Ok(()) => {}
        Err(error) => tracing::warn!(%error, "failed to write OS clipboard"),
    }
}

fn write_notification_output(notification: &NotificationOutput) {
    // Intentional TUI raw write: OSC 9/BEL must target the host terminal after draw flush.
    let mut stdout = io::stdout();
    let bytes = notification_output_bytes(notification);
    let _ = stdout.write_all(&bytes);
    let _ = stdout.flush();
}

fn notification_output_bytes(notification: &NotificationOutput) -> Vec<u8> {
    match notification.backend {
        NotifyBackend::Osc => {
            let body = sanitize_osc_text(&notification.body);
            format!("\x1b]9;{body}\x07").into_bytes()
        }
        NotifyBackend::Bell => b"\x07".to_vec(),
    }
}

fn sanitize_osc_text(text: &str) -> String {
    text.chars()
        .filter(|ch| !matches!(*ch, '\x07' | '\x1b' | '\n' | '\r'))
        .collect()
}

fn term_from_snapshot(pane_snapshot: &PaneSnapshot) -> TermEmulator {
    let snapshot = &pane_snapshot.snapshot;
    let mut term = TermEmulator::new(snapshot.cols, snapshot.rows, 10_000);
    term.set_app_cursor_keys(pane_snapshot.app_cursor_keys);
    term.set_cursor(pane_snapshot.cursor);
    let plain = snapshot_to_plain_bytes(snapshot);
    term.feed(&plain);
    term.set_cursor(pane_snapshot.cursor);
    term
}

fn snapshot_to_lines(snapshot: &GridSnapshot) -> Vec<Vec<Cell>> {
    (0..snapshot.rows)
        .map(|row| {
            (0..snapshot.cols)
                .map(|col| {
                    snapshot.cells[usize::from(row) * usize::from(snapshot.cols) + usize::from(col)]
                        .clone()
                })
                .collect()
        })
        .collect()
}

fn snapshot_to_plain_bytes(snapshot: &GridSnapshot) -> Vec<u8> {
    let mut bytes = Vec::new();
    for row in 0..snapshot.rows {
        if row > 0 {
            bytes.extend_from_slice(b"\r\n");
        }
        let mut line = String::new();
        for col in 0..snapshot.cols {
            let cell =
                &snapshot.cells[usize::from(row) * usize::from(snapshot.cols) + usize::from(col)];
            if !cell.wide_spacer {
                line.push_str(&cell.text);
            }
        }
        bytes.extend_from_slice(line.trim_end().as_bytes());
    }
    bytes
}

fn draw_client_view(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    view: &ClientView,
    mode: &UiMode,
    bind_table: &BindTable,
    status_message: Option<&str>,
    sidebar_visible: bool,
) -> Result<()> {
    terminal.draw(|frame| {
        let area = frame.area();
        let theme = Theme::detect();
        fill_rect(frame.buffer_mut(), area, Style::default().bg(theme.bg_base));
        let sidebar_w = effective_sidebar_width(area.width, sidebar_visible);
        if let Some(layout) = &view.layout {
            // Row 0: tab strip. Row `area.height - 1`: status bar. Everything
            // in between is the body (sidebar + pane area).
            let tab_strip_area = Rect {
                x: area.x,
                y: area.y,
                width: area.width,
                height: area.height.min(1),
            };
            render_tab_strip(frame.buffer_mut(), tab_strip_area, layout, &theme);

            let body_top = area.y.saturating_add(1);
            let body_height = area.height.saturating_sub(2);

            for pane in &layout.panes {
                let mut rect = ratatui_rect(pane.rect);
                rect.x = rect.x.saturating_add(sidebar_w);
                rect.y = rect.y.saturating_add(body_top);
                if let Some(mirror) = view.panes.get(&pane.pane) {
                    let current_snapshot;
                    let snapshot = if let Some(snapshot) = &mirror.snapshot {
                        snapshot
                    } else {
                        current_snapshot = mirror.term.snapshot();
                        &current_snapshot
                    };
                    if pane.focused {
                        if let Some(copy_state) = copy_state_ref(mode) {
                            render_copy_state(frame.buffer_mut(), rect, copy_state, &theme);
                        } else {
                            frame.render_widget(GridWidget { snapshot }, rect);
                        }
                    } else {
                        frame.render_widget(GridWidget { snapshot }, rect);
                    }
                    if pane.focused && snapshot.cursor.visible && copy_state_ref(mode).is_none() {
                        let cursor_x = rect
                            .x
                            .saturating_add(snapshot.cursor.col.min(rect.width.saturating_sub(1)));
                        let cursor_y = rect
                            .y
                            .saturating_add(snapshot.cursor.row.min(rect.height.saturating_sub(1)));
                        frame.set_cursor_position(Position {
                            x: cursor_x,
                            y: cursor_y,
                        });
                    }
                }
            }
            // Borderless pane chrome: a 1-column accent bar on the focused
            // pane's left edge, and a 1-column separator wherever two panes
            // are horizontally adjacent. Drawn after all pane content so it
            // overlays (rather than reserves) the edge column, matching the
            // pre-UI2 border's edge-overwrite behavior.
            render_pane_chrome(frame.buffer_mut(), layout, sidebar_w, body_top, &theme);

            if sidebar_w > 0 {
                let sidebar_area = Rect {
                    x: area.x,
                    y: body_top,
                    width: sidebar_w,
                    height: body_height,
                };
                render_sidebar(frame.buffer_mut(), sidebar_area, layout, &theme);
            }
            if let UiMode::PrefixPending {
                show_hints: true, ..
            } = mode
            {
                render_which_key(frame.buffer_mut(), area, bind_table, &theme);
            }
            if let UiMode::Diff(state) = mode {
                render_diff_overlay(frame.buffer_mut(), area, state, &theme);
            } else {
                render_status(
                    frame.buffer_mut(),
                    area,
                    layout,
                    mode,
                    bind_table.prefix(),
                    status_message,
                    &theme,
                );
            }
        }
    })?;
    Ok(())
}

fn render_diff_overlay(buf: &mut Buffer, area: Rect, state: &DiffState, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let body_height = area.height.saturating_sub(2);
    let file_width = (area.width / 3).clamp(24, 42).min(area.width);
    let header_area = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    let files_area = Rect {
        x: area.x,
        y: area.y.saturating_add(1),
        width: file_width,
        height: body_height,
    };
    let diff_area = Rect {
        x: area.x.saturating_add(file_width),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(file_width),
        height: body_height,
    };
    fill_rect(buf, area, Style::default().bg(theme.bg_base));
    render_diff_header(buf, header_area, state, theme);
    render_diff_files(buf, files_area, state, theme);
    render_diff_body(buf, diff_area, state, theme);
    render_diff_status(buf, area, state, theme);
}

fn render_diff_header(buf: &mut Buffer, area: Rect, state: &DiffState, theme: &Theme) {
    let base = Style::default().fg(theme.text_primary).bg(theme.bg_mantle);
    draw_line(buf, area, area.y, "", base);
    let path = state
        .current_file()
        .map(|file| file.path.as_str())
        .unwrap_or("no changes");
    let target = match state.target {
        DiffTarget::WorkingTree => "working",
        DiffTarget::Staged => "staged",
        DiffTarget::Rev(_) => "rev",
    };
    let left = vec![
        Segment::new(format!(" {path} "), base.add_modifier(Modifier::BOLD)),
        Segment::new(
            format!(" {target} "),
            Style::default()
                .fg(target_color(&state.target, theme))
                .bg(theme.bg_surface0)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    draw_segments(buf, area, area.y, &left, base);
    let summary = format!(
        "{} files · {} hunks ",
        state.files.len(),
        hunk_count(&state.files)
    );
    draw_right(buf, area, area.y, &summary, base.fg(theme.text_muted));
}

fn render_diff_files(buf: &mut Buffer, area: Rect, state: &DiffState, theme: &Theme) {
    let mut y = area.y;
    let bottom = area.y.saturating_add(area.height);
    for (idx, file) in state.files.iter().enumerate() {
        if y >= bottom {
            break;
        }
        let selected = idx == state.selected_file;
        let base = if selected {
            Style::default()
                .fg(theme.accent)
                .bg(theme.bg_surface0)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text_primary).bg(theme.bg_mantle)
        };
        let status = file.status.marker().to_string();
        let segments = vec![
            Segment::new(" ".to_string(), base),
            Segment::new(
                status,
                base.fg(status_color(file.status, theme))
                    .add_modifier(Modifier::BOLD),
            ),
            Segment::new(format!(" {} ", file.path), base),
            Segment::new(
                format!("{} hunks", file.hunks.len()),
                base.fg(theme.text_muted),
            ),
        ];
        draw_segments(buf, area, y, &segments, base);
        y = y.saturating_add(1);
    }
    while y < bottom {
        draw_line(
            buf,
            area,
            y,
            "",
            Style::default().fg(theme.text_muted).bg(theme.bg_mantle),
        );
        y = y.saturating_add(1);
    }
}

fn render_diff_body(buf: &mut Buffer, area: Rect, state: &DiffState, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let mut lines = Vec::<DiffRenderLine>::new();
    if let Some(file) = state.current_file() {
        for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
            let selected = hunk_idx == state.selected_hunk;
            // No highlight band: the hunk header line shares the body's
            // plain `bg_base`, colored via foreground only (sapphire `info`).
            lines.push(DiffRenderLine::new(
                vec![
                    Segment::new(
                        format_hunk_header(&hunk.header),
                        Style::default()
                            .fg(theme.info)
                            .bg(theme.bg_base)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Segment::new(
                        format!(" hunk {}/{} ", hunk_idx + 1, file.hunks.len()),
                        Style::default().fg(theme.text_muted).bg(theme.bg_base),
                    ),
                ],
                Style::default().fg(theme.info).bg(theme.bg_base),
                selected,
            ));
            let mode = if state.view_mode == ViewMode::Auto && area.width >= 160 {
                ViewMode::SideBySide
            } else if state.view_mode == ViewMode::Auto {
                ViewMode::Unified
            } else {
                state.view_mode
            };
            match mode {
                ViewMode::Unified | ViewMode::Auto => {
                    append_unified_lines(&mut lines, hunk, selected, theme)
                }
                ViewMode::SideBySide => {
                    append_side_by_side_lines(&mut lines, hunk, area.width, selected, theme);
                }
            }
        }
        if file.binary {
            let style = Style::default().fg(theme.info).bg(theme.bg_base);
            lines.push(DiffRenderLine::plain(
                "binary file differs".to_string(),
                style,
                false,
            ));
        }
    }
    if lines.is_empty() {
        let style = Style::default().fg(theme.text_muted).bg(theme.bg_base);
        lines.push(DiffRenderLine::plain(
            "No changes".to_string(),
            style,
            false,
        ));
    }
    for row in 0..area.height {
        let y = area.y.saturating_add(row);
        let idx = state.scroll.saturating_add(usize::from(row));
        if let Some(line) = lines.get(idx) {
            let content_area = if line.rail && area.width > 1 {
                set_symbol(
                    buf,
                    area.x,
                    y,
                    glyph::RAIL,
                    Style::default()
                        .fg(theme.accent)
                        .bg(line.fill.bg.unwrap_or(theme.bg_base)),
                );
                Rect {
                    x: area.x.saturating_add(1),
                    y: area.y,
                    width: area.width.saturating_sub(1),
                    height: area.height,
                }
            } else {
                area
            };
            draw_segments(buf, content_area, y, &line.segments, line.fill);
        } else {
            draw_line(buf, area, y, "", Style::default().bg(theme.bg_base));
        }
    }
}

struct DiffRenderLine {
    segments: Vec<Segment>,
    fill: Style,
    rail: bool,
}

impl DiffRenderLine {
    fn new(segments: Vec<Segment>, fill: Style, rail: bool) -> Self {
        Self {
            segments,
            fill,
            rail,
        }
    }

    fn plain(text: String, style: Style, rail: bool) -> Self {
        Self {
            segments: vec![Segment::new(text, style)],
            fill: style,
            rail,
        }
    }
}

struct Segment {
    text: String,
    style: Style,
}

impl Segment {
    fn new(text: String, style: Style) -> Self {
        Self { text, style }
    }
}

fn append_unified_lines(out: &mut Vec<DiffRenderLine>, hunk: &Hunk, selected: bool, theme: &Theme) {
    let mut index = 0;
    while index < hunk.lines.len() {
        if index + 1 < hunk.lines.len()
            && let (DiffLine::Del(old, old_no), DiffLine::Add(new, new_no)) =
                (&hunk.lines[index], &hunk.lines[index + 1])
        {
            let old_fill = Style::default()
                .fg(theme.text_primary)
                .bg(theme.bg_del_tint);
            let new_fill = Style::default()
                .fg(theme.text_primary)
                .bg(theme.bg_add_tint);
            out.push(diff_line(
                (Some(*old_no), None),
                "-",
                old.trim_end(),
                old_fill,
                theme.state_blocked,
                selected,
                theme,
            ));
            out.push(diff_line(
                (None, Some(*new_no)),
                "+",
                new.trim_end(),
                new_fill,
                theme.state_done,
                selected,
                theme,
            ));
            index += 2;
            continue;
        }
        match &hunk.lines[index] {
            DiffLine::Context(text, old, new) => {
                let fill = Style::default().fg(theme.text_primary).bg(theme.bg_base);
                out.push(diff_line(
                    (Some(*old), Some(*new)),
                    " ",
                    text.trim_end(),
                    fill,
                    theme.text_muted,
                    selected,
                    theme,
                ));
            }
            DiffLine::Add(text, new) => out.push(diff_line(
                (None, Some(*new)),
                "+",
                text.trim_end(),
                Style::default()
                    .fg(theme.text_primary)
                    .bg(theme.bg_add_tint),
                theme.state_done,
                selected,
                theme,
            )),
            DiffLine::Del(text, old) => out.push(diff_line(
                (Some(*old), None),
                "-",
                text.trim_end(),
                Style::default()
                    .fg(theme.text_primary)
                    .bg(theme.bg_del_tint),
                theme.state_blocked,
                selected,
                theme,
            )),
        }
        index += 1;
    }
}

fn diff_line(
    line_numbers: (Option<u32>, Option<u32>),
    sign: &str,
    text: &str,
    fill: Style,
    sign_color: RatatuiColor,
    rail: bool,
    theme: &Theme,
) -> DiffRenderLine {
    let (old_no, new_no) = line_numbers;
    let muted = fill.fg(theme.text_muted);
    DiffRenderLine::new(
        vec![
            Segment::new(
                old_no.map_or_else(|| "    ".to_string(), |no| format!("{no:>4}")),
                muted,
            ),
            Segment::new(" ".to_string(), muted),
            Segment::new(
                new_no.map_or_else(|| "    ".to_string(), |no| format!("{no:>4}")),
                muted,
            ),
            Segment::new(" ".to_string(), muted),
            Segment::new(
                sign.to_string(),
                fill.fg(sign_color).add_modifier(Modifier::BOLD),
            ),
            Segment::new(text.to_string(), fill),
        ],
        fill,
        rail,
    )
}

fn append_side_by_side_lines(
    out: &mut Vec<DiffRenderLine>,
    hunk: &Hunk,
    width: u16,
    selected: bool,
    theme: &Theme,
) {
    let half = usize::from(width.saturating_sub(3) / 2).max(12);
    for SideBySideLine {
        left_no,
        left,
        right_no,
        right,
        changed,
    } in side_by_side_pairs(hunk)
    {
        let left = left.unwrap_or_default();
        let right = right.unwrap_or_default();
        let fill = Style::default().fg(theme.text_primary).bg(if changed {
            theme.bg_surface0
        } else {
            theme.bg_base
        });
        out.push(DiffRenderLine::new(
            vec![
                Segment::new(
                    format!("{:>4} ", left_no.map_or(String::new(), |no| no.to_string())),
                    fill.fg(theme.text_muted),
                ),
                Segment::new(
                    format!(
                        "{:<left_width$}",
                        truncate_to_width(left.trim_end(), half.saturating_sub(6)),
                        left_width = half.saturating_sub(5)
                    ),
                    fill,
                ),
                Segment::new(" | ".to_string(), fill.fg(theme.text_muted)),
                Segment::new(
                    format!(
                        "{:>4} ",
                        right_no.map_or(String::new(), |no| no.to_string())
                    ),
                    fill.fg(theme.text_muted),
                ),
                Segment::new(
                    truncate_to_width(right.trim_end(), half.saturating_sub(6)),
                    fill,
                ),
            ],
            fill,
            selected,
        ));
    }
}

fn render_diff_status(buf: &mut Buffer, area: Rect, state: &DiffState, theme: &Theme) {
    let y = area.y.saturating_add(area.height.saturating_sub(1));
    let mut text = format!(" view={:?} cwd={} ", state.view_mode, state.cwd.display());
    if state.confirm_discard {
        text.push_str(" | discard hunk? y/n");
    } else if let Some(status) = &state.status {
        text.push_str(" | ");
        text.push_str(status);
    }
    let status_area = Rect {
        x: area.x,
        y,
        width: area.width,
        height: 1,
    };
    render_status_base(buf, status_area, y, theme);
    let mode = format!(" {} ", state_mode_label());
    draw_segments(
        buf,
        status_area,
        y,
        &[
            Segment::new(
                mode,
                Style::default()
                    .fg(theme.info)
                    .bg(theme.bg_mantle)
                    .add_modifier(Modifier::BOLD),
            ),
            Segment::new(
                text,
                Style::default().fg(theme.text_muted).bg(theme.bg_mantle),
            ),
        ],
        Style::default().fg(theme.text_muted).bg(theme.bg_mantle),
    );
}

fn format_hunk_header(header: &str) -> String {
    header.trim_end().to_string()
}

fn state_mode_label() -> &'static str {
    "DIFF"
}

fn status_color(status: FileStatus, theme: &Theme) -> RatatuiColor {
    match status {
        FileStatus::Modified => theme.state_working,
        FileStatus::Added => theme.state_done,
        FileStatus::Deleted => theme.state_blocked,
        FileStatus::Renamed => theme.info,
    }
}

fn target_color(target: &DiffTarget, theme: &Theme) -> RatatuiColor {
    match target {
        DiffTarget::WorkingTree => theme.state_working,
        DiffTarget::Staged => theme.state_done,
        DiffTarget::Rev(_) => theme.info,
    }
}

fn fill_rect(buf: &mut Buffer, area: Rect, style: Style) {
    for y in area.y..area.y.saturating_add(area.height) {
        for x in area.x..area.x.saturating_add(area.width) {
            set_symbol(buf, x, y, " ", style);
        }
    }
}

fn draw_line(buf: &mut Buffer, area: Rect, y: u16, text: &str, style: Style) {
    if y < area.y || y >= area.y.saturating_add(area.height) {
        return;
    }
    for x in area.x..area.x.saturating_add(area.width) {
        set_symbol(buf, x, y, " ", style);
    }
    let truncated = truncate_to_width(text, usize::from(area.width));
    let mut x = area.x;
    for ch in truncated.chars() {
        if x >= area.x.saturating_add(area.width) {
            break;
        }
        set_symbol(buf, x, y, &ch.to_string(), style);
        x = x.saturating_add(u16::try_from(ch.width().unwrap_or(1)).unwrap_or(1).max(1));
    }
}

fn draw_segments(buf: &mut Buffer, area: Rect, y: u16, segments: &[Segment], fill: Style) {
    if y < area.y || y >= area.y.saturating_add(area.height) {
        return;
    }
    for x in area.x..area.x.saturating_add(area.width) {
        set_symbol(buf, x, y, " ", fill);
    }
    let mut x = area.x;
    let right = area.x.saturating_add(area.width);
    for segment in segments {
        for ch in segment.text.chars() {
            if x >= right {
                return;
            }
            let width = u16::try_from(ch.width().unwrap_or(1)).unwrap_or(1).max(1);
            if x.saturating_add(width) > right {
                return;
            }
            set_symbol(buf, x, y, &ch.to_string(), segment.style);
            x = x.saturating_add(width);
        }
    }
}

fn draw_text_at(buf: &mut Buffer, x: u16, y: u16, text: &str, style: Style, clip: Rect) {
    if y < clip.y
        || y >= clip.y.saturating_add(clip.height)
        || x >= clip.x.saturating_add(clip.width)
    {
        return;
    }
    let mut x = x;
    let right = clip.x.saturating_add(clip.width);
    for ch in text.chars() {
        if x >= right {
            break;
        }
        set_symbol(buf, x, y, &ch.to_string(), style);
        x = x.saturating_add(u16::try_from(ch.width().unwrap_or(1)).unwrap_or(1).max(1));
    }
}

fn draw_right(buf: &mut Buffer, area: Rect, y: u16, text: &str, style: Style) {
    let width = u16::try_from(text.width()).unwrap_or(area.width);
    let x = area
        .x
        .saturating_add(area.width.saturating_sub(width).min(area.width));
    draw_text_at(buf, x, y, text, style, area);
}

fn render_status_base(buf: &mut Buffer, area: Rect, y: u16, theme: &Theme) {
    draw_line(
        buf,
        area,
        y,
        "",
        Style::default().fg(theme.text_muted).bg(theme.bg_mantle),
    );
}

/// Flat (borderless) mantle panel used by the which-key overlay: no box
/// drawing, just a solid fill and a muted heading on its top row.
fn render_panel(buf: &mut Buffer, area: Rect, heading: &str, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let fill = Style::default().fg(theme.text_primary).bg(theme.bg_mantle);
    fill_rect(buf, area, fill);
    draw_text_at(
        buf,
        area.x.saturating_add(2),
        area.y,
        heading,
        Style::default().fg(theme.text_muted).bg(theme.bg_mantle),
        area,
    );
}

fn search_contains(
    search: Option<&copy_mode::SearchState>,
    row: usize,
    col: usize,
    query_width: usize,
) -> bool {
    let Some(search) = search else {
        return false;
    };
    search
        .matches
        .iter()
        .any(|pos| pos.row == row && col >= pos.col && col < pos.col.saturating_add(query_width))
}

/// One entry in the sidebar's `tabs` section. `LayoutView` only carries a
/// `cwd` for panes of the currently-active tab (`layout.panes`), so the
/// second cwd line is necessarily scoped to the focused pane and only ever
/// populated for the active tab entry.
#[derive(Clone, Debug, Eq, PartialEq)]
struct SidebarTabEntry {
    title: String,
    active: bool,
    cwd_basename: Option<String>,
}

/// Pure line-construction for the sidebar's `tabs` section, kept separate
/// from buffer painting so the tab/cwd logic is unit-testable.
fn sidebar_tab_entries(layout: &LayoutView) -> Vec<SidebarTabEntry> {
    let focused_cwd = focused_cwd_basename(layout);
    layout
        .tabs
        .iter()
        .map(|tab| SidebarTabEntry {
            title: tab.title.clone(),
            active: tab.active,
            cwd_basename: if tab.active {
                focused_cwd.clone()
            } else {
                None
            },
        })
        .collect()
}

/// Basename of the focused pane's cwd, if known.
fn focused_cwd_basename(layout: &LayoutView) -> Option<String> {
    layout
        .panes
        .iter()
        .find(|pane| pane.focused)
        .and_then(|pane| pane.cwd.as_deref())
        .and_then(|cwd| Path::new(cwd).file_name())
        .map(|name| name.to_string_lossy().into_owned())
}

/// Flattened `(pane, agent)` rows for the sidebar's `agents` section, in tab
/// order — a pure projection of `layout.tabs[].panes` kept separate from
/// buffer painting so row order/content is unit-testable.
fn sidebar_agent_entries(layout: &LayoutView) -> Vec<&muster_proto::PaneAgentView> {
    layout
        .tabs
        .iter()
        .flat_map(|tab| tab.panes.iter())
        .collect()
}

/// Renders the UI2 sidebar: a `tabs` section (tab selector + focused pane's
/// cwd), a `new`/`menu` hint row, and an `agents` section listing every
/// pane's status dot / agent kind / time-in-state. The focused pane's row
/// (in whichever section it appears) gets a `surface0` band + bold text.
/// The bottom-right corner always shows the `«` collapse hint.
fn render_sidebar(buf: &mut Buffer, area: Rect, layout: &LayoutView, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let base_style = Style::default().bg(theme.bg_mantle).fg(theme.text_muted);
    let bottom = area.y.saturating_add(area.height);
    // The very last row is always reserved for the collapse hint.
    let content_bottom = bottom.saturating_sub(1);
    let mut y = area.y;

    draw_sidebar_line(buf, area, y, "  tabs", base_style);
    y = y.saturating_add(1);

    'tabs: for entry in sidebar_tab_entries(layout) {
        if y >= content_bottom {
            break;
        }
        let title_style = if entry.active {
            base_style
                .bg(theme.bg_surface0)
                .fg(theme.text_primary)
                .add_modifier(Modifier::BOLD)
        } else {
            base_style
        };
        draw_sidebar_line(
            buf,
            area,
            y,
            &format!(" {} {}", glyph::BULLET, entry.title),
            title_style,
        );
        y = y.saturating_add(1);
        if let Some(cwd) = &entry.cwd_basename {
            if y >= content_bottom {
                break 'tabs;
            }
            draw_sidebar_line(buf, area, y, "", base_style);
            draw_text_at(
                buf,
                area.x.saturating_add(3),
                y,
                cwd,
                base_style.fg(theme.accent2),
                area,
            );
            y = y.saturating_add(1);
        }
    }

    if y < content_bottom {
        draw_sidebar_line(buf, area, y, "", base_style);
        draw_text_at(buf, area.x.saturating_add(2), y, "new", base_style, area);
        draw_right(buf, area, y, "menu ", base_style);
        y = y.saturating_add(1);
    }

    if y < content_bottom {
        draw_sidebar_line(buf, area, y, "  agents", base_style);
        draw_right(buf, area, y, "grouped ", base_style);
        y = y.saturating_add(1);
    }

    for pane in sidebar_agent_entries(layout) {
        if y >= content_bottom {
            break;
        }
        let focused = layout.focused == pane.pane;
        let (dot, dot_color) = agent_dot(pane.agent.state, theme);
        let style = if focused {
            Style::default()
                .bg(theme.bg_surface0)
                .add_modifier(Modifier::BOLD)
        } else {
            base_style
        };
        draw_sidebar_line(buf, area, y, "", style);
        let name = agent_kind_label(&pane.agent.kind);
        draw_text_at(
            buf,
            area.x.saturating_add(1),
            y,
            dot,
            style.fg(dot_color),
            area,
        );
        draw_text_at(
            buf,
            area.x.saturating_add(3),
            y,
            &name,
            style.fg(theme.text_primary),
            area,
        );
        let elapsed = format_since(pane.agent.since_ms);
        draw_right(
            buf,
            area,
            y,
            &format!("{elapsed} "),
            style.fg(theme.text_muted),
        );
        y = y.saturating_add(1);
    }

    while y < content_bottom {
        draw_sidebar_line(buf, area, y, "", base_style);
        y = y.saturating_add(1);
    }

    draw_sidebar_line(buf, area, content_bottom, "", base_style);
    draw_right(
        buf,
        area,
        content_bottom,
        &format!("{} ", glyph::COLLAPSE),
        base_style,
    );
}

fn draw_sidebar_line(buf: &mut Buffer, area: Rect, y: u16, text: &str, style: Style) {
    for x in area.x..area.x.saturating_add(area.width) {
        set_symbol(buf, x, y, " ", style);
    }
    let truncated = truncate_to_width(text, usize::from(area.width));
    for (offset, ch) in truncated.chars().enumerate() {
        let Ok(offset) = u16::try_from(offset) else {
            break;
        };
        if offset >= area.width {
            break;
        }
        set_symbol(
            buf,
            area.x.saturating_add(offset),
            y,
            &ch.to_string(),
            style,
        );
    }
}

fn agent_dot(state: AgentState, theme: &Theme) -> (&'static str, RatatuiColor) {
    match state {
        AgentState::Working => (glyph::DOT, theme.state_working),
        AgentState::Blocked => (glyph::BLOCKED, theme.state_blocked),
        AgentState::Done => (glyph::CHECK, theme.state_done),
        AgentState::Idle => (glyph::IDLE, theme.text_muted_weak),
    }
}

fn agent_kind_label(kind: &AgentKind) -> String {
    match kind {
        AgentKind::Unknown => "?".to_string(),
        AgentKind::Shell => "shell".to_string(),
        AgentKind::Claude => "claude".to_string(),
        AgentKind::Codex => "codex".to_string(),
        AgentKind::Custom(name) => name.clone(),
    }
}

/// Formats a duration in milliseconds as a short human-readable string
/// (`"12s"`, `"4m12s"`, `"1h03m"`) for the sidebar's time-in-state column.
fn format_since(ms: u64) -> String {
    let total_secs = ms / 1000;
    if total_secs < 60 {
        format!("{total_secs}s")
    } else if total_secs < 3600 {
        format!("{}m{:02}s", total_secs / 60, total_secs % 60)
    } else {
        format!("{}h{:02}m", total_secs / 3600, (total_secs % 3600) / 60)
    }
}

fn copy_state_ref(mode: &UiMode) -> Option<&copy_mode::CopyState> {
    match mode {
        UiMode::Copy(state) => Some(state),
        UiMode::CopySearch { state, .. } => Some(state),
        _ => None,
    }
}

fn ratatui_rect(rect: muster_core::Rect) -> Rect {
    Rect {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
    }
}

/// UI2 tab strip pill: label text plus whether it's the active tab (drives
/// pill styling). Pulled out as a pure function so the strip's content can
/// be unit-tested without a `Buffer`.
struct TabPill {
    label: String,
    active: bool,
}

fn tab_strip_pills(layout: &LayoutView) -> Vec<TabPill> {
    layout
        .tabs
        .iter()
        .map(|tab| TabPill {
            label: format!(" {} ", tab.title),
            active: tab.active,
        })
        .collect()
}

/// Renders the top-of-screen tab strip: one pill per tab (active = accent
/// fill + bold base text, inactive = muted text on mantle), followed by a
/// muted ` + ` new-tab hint. The whole strip sits on a mantle background.
fn render_tab_strip(buf: &mut Buffer, area: Rect, layout: &LayoutView, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let y = area.y;
    draw_line(buf, area, y, "", Style::default().bg(theme.bg_mantle));
    let right = area.x.saturating_add(area.width);
    let mut x = area.x;
    for pill in tab_strip_pills(layout) {
        if x >= right {
            break;
        }
        let style = if pill.active {
            Style::default()
                .fg(theme.bg_base)
                .bg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text_muted).bg(theme.bg_mantle)
        };
        x = draw_run(buf, x, y, right, &pill.label, style);
    }
    if x < right {
        draw_run(
            buf,
            x,
            y,
            right,
            " + ",
            Style::default().fg(theme.text_muted).bg(theme.bg_mantle),
        );
    }
}

/// Draws `text` starting at `(x, y)`, stopping at the exclusive `right`
/// column boundary, and returns the column just past the last glyph drawn.
fn draw_run(buf: &mut Buffer, x: u16, y: u16, right: u16, text: &str, style: Style) -> u16 {
    let mut x = x;
    for ch in text.chars() {
        if x >= right {
            break;
        }
        let width = u16::try_from(ch.width().unwrap_or(1)).unwrap_or(1).max(1);
        if x.saturating_add(width) > right {
            break;
        }
        set_symbol(buf, x, y, &ch.to_string(), style);
        x = x.saturating_add(width);
    }
    x
}

/// Borderless pane chrome, drawn once per frame after all pane content: a
/// 1-column accent (`RAIL`) bar on the focused pane's left edge, and a
/// 1-column `VERTICAL` separator (in `separator` color) wherever two panes
/// are horizontally adjacent. Both overlay (rather than reserve) the edge
/// column of the pane whose rect they're drawn against, matching the old
/// bordered UI's edge-overwrite behavior but at 1 column instead of 2.
///
/// `sidebar_w`/`body_top` translate the server's pane-area-local rects
/// (`layout.panes[].rect`) into screen coordinates.
fn render_pane_chrome(
    buf: &mut Buffer,
    layout: &LayoutView,
    sidebar_w: u16,
    body_top: u16,
    theme: &Theme,
) {
    for pane in &layout.panes {
        let rect = pane.rect;
        if rect.width == 0 || rect.height == 0 {
            continue;
        }
        let screen_x = rect.x.saturating_add(sidebar_w);
        let screen_y = rect.y.saturating_add(body_top);
        if pane.focused {
            // pane 本体の左端列を潰すとコンテンツ 1 桁が隠れるため、
            // 左隣の列(セパレータ列 or サイドバー右端)にバーを描く。
            // 左隣が存在しない(サイドバー非表示の最左 pane)場合のみ
            // 自身の左端列へフォールバックする。
            let bar_x = screen_x.saturating_sub(u16::from(screen_x > 0));
            let style = Style::default().fg(theme.accent);
            for row in 0..rect.height {
                set_symbol(buf, bar_x, screen_y.saturating_add(row), glyph::RAIL, style);
            }
        }
        // Only the pane on the left of a shared boundary draws the
        // separator column, so each internal boundary gets exactly one.
        let right_edge = rect.x.saturating_add(rect.width);
        for other in &layout.panes {
            if other.pane == pane.pane || other.rect.x != right_edge {
                continue;
            }
            let overlap_top = rect.y.max(other.rect.y);
            let overlap_bottom = rect
                .y
                .saturating_add(rect.height)
                .min(other.rect.y.saturating_add(other.rect.height));
            if overlap_top >= overlap_bottom {
                continue;
            }
            let sep_x = screen_x.saturating_add(rect.width.saturating_sub(1));
            let style = Style::default().fg(theme.separator);
            for row in overlap_top..overlap_bottom {
                set_symbol(
                    buf,
                    sep_x,
                    row.saturating_add(body_top),
                    glyph::VERTICAL,
                    style,
                );
            }
        }
    }
}

/// UI2 bottom bar: a single flat `bg_mantle` row. The mode word is muted in
/// `NORMAL`, and bold-`accent` for any other mode (COPY/RESIZE/DIFF all
/// share this styling — mode-specific coloring was a UI1 concept dropped in
/// favor of the flatter look); a pending prefix chord is called out in
/// `working` (yellow); the unread badge stays right-aligned. The mode-word
/// and badge *text* (`NORMAL`, `✓N`, `⛔N`) are unchanged for E2E/regression
/// compatibility — only the styling changed.
fn render_status(
    buf: &mut Buffer,
    area: Rect,
    layout: &LayoutView,
    mode: &UiMode,
    prefix: KeyChord,
    status_message: Option<&str>,
    theme: &Theme,
) {
    if area.height == 0 {
        return;
    }
    let y = area.y.saturating_add(area.height.saturating_sub(1));
    render_status_base(buf, area, y, theme);

    let mode_style = if matches!(mode, UiMode::Normal | UiMode::PrefixPending { .. }) {
        Style::default().fg(theme.text_muted).bg(theme.bg_mantle)
    } else {
        Style::default()
            .fg(theme.accent)
            .bg(theme.bg_mantle)
            .add_modifier(Modifier::BOLD)
    };
    let mut segments = vec![Segment::new(format!(" {} ", mode.label()), mode_style)];
    if mode.prefix_pending() {
        segments.push(Segment::new(
            format!(" {prefix}… "),
            Style::default()
                .fg(theme.state_working)
                .bg(theme.bg_mantle)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(message) = status_message {
        segments.push(Segment::new(
            format!(" | {message}"),
            Style::default().fg(theme.text_muted).bg(theme.bg_mantle),
        ));
    }
    draw_segments(
        buf,
        area,
        y,
        &segments,
        Style::default().bg(theme.bg_mantle),
    );

    let badge = unread_badge(layout.unread_done, layout.unread_blocked);
    if !badge.is_empty() {
        let badge_width = u16::try_from(badge.width()).unwrap_or(0);
        let start_x = area
            .x
            .saturating_add(area.width.saturating_sub(badge_width).saturating_sub(1));
        let mut x = start_x;
        for ch in badge.chars() {
            let style = if ch == '✓' {
                Style::default()
                    .fg(theme.state_done)
                    .bg(theme.bg_mantle)
                    .add_modifier(Modifier::BOLD)
            } else if ch == '⛔' {
                Style::default()
                    .fg(theme.state_blocked)
                    .bg(theme.bg_mantle)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.text_primary).bg(theme.bg_mantle)
            };
            set_symbol(buf, x, y, &ch.to_string(), style);
            x = x.saturating_add(u16::try_from(ch.width().unwrap_or(1)).unwrap_or(1).max(1));
        }
    }
}

/// Status bar badge for unread done/blocked panes (e.g. `"\u{2713}2 \u{26d4}1"`).
/// Either half is omitted when its count is zero; the whole badge is empty
/// when both are zero.
fn unread_badge(unread_done: usize, unread_blocked: usize) -> String {
    let mut badge = String::new();
    if unread_done > 0 {
        badge.push_str(&format!("{}{unread_done}", glyph::CHECK));
    }
    if unread_blocked > 0 {
        if !badge.is_empty() {
            badge.push(' ');
        }
        badge.push_str(&format!("{}{unread_blocked}", glyph::BLOCKED));
    }
    badge
}

fn render_which_key(buf: &mut Buffer, area: Rect, bind_table: &BindTable, theme: &Theme) {
    let hints = bind_table.hints(KeyMode::Normal, true);
    if hints.is_empty() || area.width == 0 || area.height <= 2 {
        return;
    }
    let panel_width = area.width.saturating_sub(2).max(1);
    let cols = usize::from(panel_width / 28).max(1);
    let rows_needed = hints.len().div_ceil(cols);
    let max_height = (area.height.saturating_mul(40) / 100).max(3);
    let row_count = u16::try_from(rows_needed)
        .unwrap_or(max_height)
        .min(max_height.saturating_sub(2))
        .max(1);
    let panel_height = row_count.saturating_add(2);
    let panel = Rect {
        x: area.x.saturating_add(1),
        y: area
            .y
            .saturating_add(area.height.saturating_sub(panel_height)),
        width: panel_width,
        height: panel_height,
    };
    render_panel(buf, panel, "keys", theme);
    for (index, (key, action)) in hints.iter().enumerate() {
        let col = index / usize::from(row_count.max(1));
        if col >= cols {
            break;
        }
        let row = index % usize::from(row_count.max(1));
        let x = panel
            .x
            .saturating_add(2)
            .saturating_add(u16::try_from(col * 28).unwrap_or(0));
        let y = panel
            .y
            .saturating_add(1)
            .saturating_add(u16::try_from(row).unwrap_or(0));
        // キー列は最長キー("ctrl+b" 等 7 桁)+ 2 桁ギャップを確保する。
        // 4 桁固定だと長いキーがアクション名と密着する。
        let key_text = format!("{key:>7}");
        draw_text_at(
            buf,
            x,
            y,
            &key_text,
            Style::default()
                .fg(theme.accent)
                .bg(theme.bg_mantle)
                .add_modifier(Modifier::BOLD),
            panel,
        );
        draw_text_at(
            buf,
            x.saturating_add(9),
            y,
            &truncate_to_width(action, 17),
            Style::default().fg(theme.text_primary).bg(theme.bg_mantle),
            panel,
        );
    }
}

fn render_copy_state(buf: &mut Buffer, area: Rect, state: &copy_mode::CopyState, theme: &Theme) {
    let selection = state.selection_bounds();
    let search_width = state.search.as_ref().map(|search| search.query.width());
    for (visible_row, line) in state.viewport().iter().enumerate() {
        let Ok(row) = u16::try_from(visible_row) else {
            break;
        };
        if row >= area.height {
            break;
        }
        let absolute_row = state.scroll_top + visible_row;
        let mut col = 0_u16;
        for cell in line {
            if cell.wide_spacer {
                continue;
            }
            if col >= area.width {
                break;
            }
            let mut flags = cell.flags;
            let selected = selection_contains(selection, absolute_row, usize::from(col));
            let search_hit = search_contains(
                state.search.as_ref(),
                absolute_row,
                usize::from(col),
                search_width.unwrap_or(0),
            );
            if selected {
                flags.reverse = false;
            }
            let mut cell_style = style(cell.fg, cell.bg, flags);
            if selected {
                cell_style = cell_style.bg(theme.bg_surface0);
            } else if search_hit {
                cell_style = cell_style.bg(theme.bg_surface0).fg(theme.state_working);
            }
            if let Some(buf_cell) = buf.cell_mut((area.x + col, area.y + row)) {
                buf_cell.set_symbol(&cell.text).set_style(cell_style);
            }
            col = col.saturating_add(u16::try_from(cell.text.width()).unwrap_or(1).max(1));
        }
        while col < area.width {
            let selected = selection_contains(selection, absolute_row, usize::from(col));
            let flags = CellFlags::default();
            let mut fill = style(TermColor::Default, TermColor::Default, flags);
            if selected {
                fill = fill.bg(theme.bg_surface0);
            }
            set_symbol(buf, area.x + col, area.y + row, " ", fill);
            col = col.saturating_add(1);
        }
    }
    let label = format!(
        " COPY {}/{} ",
        state.cursor.row.saturating_add(1),
        state.line_count()
    );
    let x = area.x.saturating_add(
        area.width
            .saturating_sub(u16::try_from(label.len()).unwrap_or(0)),
    );
    // Flat indicator: colored bold text only, no block-fill background — the
    // pane content already painted under it (via the loop above) shows
    // through, since `set_style` only overwrites style components that are
    // `Some(..)` and this style leaves `bg` unset.
    let label_style = Style::default()
        .fg(theme.state_done)
        .add_modifier(Modifier::BOLD);
    for (offset, ch) in label.chars().enumerate() {
        let Ok(offset) = u16::try_from(offset) else {
            break;
        };
        if offset >= area.width {
            break;
        }
        set_symbol(
            buf,
            x.saturating_add(offset),
            area.y,
            &ch.to_string(),
            label_style,
        );
    }
}

fn selection_contains(
    selection: Option<(copy_mode::Pos, copy_mode::Pos)>,
    row: usize,
    col: usize,
) -> bool {
    let Some((start, end)) = selection else {
        return false;
    };
    let pos = copy_mode::Pos { row, col };
    pos >= start && pos <= end
}

fn truncate_to_width(text: &str, max_width: usize) -> String {
    let mut width = 0;
    let mut out = String::new();
    for ch in text.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if width + ch_width > max_width {
            break;
        }
        width += ch_width;
        out.push(ch);
    }
    out
}

fn set_symbol(buf: &mut Buffer, x: u16, y: u16, symbol: &str, style: Style) {
    if let Some(cell) = buf.cell_mut((x, y)) {
        cell.set_symbol(symbol).set_style(style);
    }
}

fn resize(child: &mut PtyChild, term: &mut TermEmulator, cols: u16, rows: u16) -> Result<()> {
    term.resize(cols, rows);
    child
        .master
        .resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(map_pty_error)?;
    Ok(())
}

fn draw(terminal: &mut Terminal<CrosstermBackend<Stdout>>, snapshot: &GridSnapshot) -> Result<()> {
    terminal.draw(|frame| {
        frame.render_widget(GridWidget { snapshot }, frame.area());
        if snapshot.cursor.visible {
            frame.set_cursor_position(Position {
                x: snapshot.cursor.col,
                y: snapshot.cursor.row,
            });
        }
    })?;
    Ok(())
}

struct GridWidget<'a> {
    snapshot: &'a GridSnapshot,
}

impl Widget for GridWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let rows = self.snapshot.rows.min(area.height);
        let cols = self.snapshot.cols.min(area.width);

        for row in 0..rows {
            for col in 0..cols {
                let cell = &self.snapshot.cells
                    [usize::from(row) * usize::from(self.snapshot.cols) + usize::from(col)];
                if cell.wide_spacer {
                    continue;
                }

                let x = area.x + col;
                let y = area.y + row;
                let width = UnicodeWidthStr::width(cell.text.as_str());
                if width == 0 {
                    continue;
                }
                if cell.wide && col + 1 >= cols {
                    continue;
                }
                if let Some(buf_cell) = buf.cell_mut((x, y)) {
                    buf_cell
                        .set_symbol(&cell.text)
                        .set_style(style(cell.fg, cell.bg, cell.flags));
                }
            }
        }
    }
}

fn style(fg: TermColor, bg: TermColor, flags: CellFlags) -> Style {
    let mut modifier = Modifier::empty();
    if flags.bold {
        modifier |= Modifier::BOLD;
    }
    if flags.italic {
        modifier |= Modifier::ITALIC;
    }
    if flags.underline {
        modifier |= Modifier::UNDERLINED;
    }
    if flags.reverse {
        modifier |= Modifier::REVERSED;
    }
    if flags.dim {
        modifier |= Modifier::DIM;
    }
    if flags.strikethrough {
        modifier |= Modifier::CROSSED_OUT;
    }

    Style::default()
        .fg(ratatui_color(fg))
        .bg(ratatui_color(bg))
        .add_modifier(modifier)
}

fn ratatui_color(color: TermColor) -> RatatuiColor {
    match color {
        TermColor::Default => RatatuiColor::Reset,
        TermColor::Indexed(index) => RatatuiColor::Indexed(index),
        TermColor::Rgb(r, g, b) => RatatuiColor::Rgb(r, g, b),
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

pub fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    let _ = execute!(stdout, LeaveAlternateScreen);
}

struct PtyChild {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

impl PtyChild {
    fn spawn(command: Option<&str>, cols: u16, rows: u16) -> Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(map_pty_error)?;

        let mut cmd = CommandBuilder::new(default_shell());
        if let Some(command) = command {
            cmd.args(["-lc", command]);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("MUSTER", "1");

        let child = pair.slave.spawn_command(cmd).map_err(map_pty_error)?;
        Ok(Self {
            master: pair.master,
            child,
        })
    }
}

fn default_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string())
}

fn map_pty_error(error: impl std::fmt::Display) -> ClientError {
    ClientError::Pty(error.to_string())
}

#[cfg(test)]
mod copy_mode_tests {
    use super::copy_mode::{CopyState, Move, Pos, extract_range, find_matches};
    use muster_term::{Cell, CellFlags, Color};

    fn cell(text: &str) -> Cell {
        Cell {
            text: text.to_string(),
            fg: Color::Default,
            bg: Color::Default,
            flags: CellFlags::default(),
            wide: false,
            wide_spacer: false,
        }
    }

    fn wide(text: &str) -> Vec<Cell> {
        let mut chars = text.chars();
        let first = chars.next().expect("wide char");
        let mut cells = vec![Cell {
            text: first.to_string(),
            fg: Color::Default,
            bg: Color::Default,
            flags: CellFlags::default(),
            wide: true,
            wide_spacer: false,
        }];
        cells.push(Cell {
            text: " ".to_string(),
            fg: Color::Default,
            bg: Color::Default,
            flags: CellFlags::default(),
            wide: false,
            wide_spacer: true,
        });
        cells.extend(chars.map(|ch| cell(&ch.to_string())));
        cells
    }

    fn line(text: &str) -> Vec<Cell> {
        text.chars().map(|ch| cell(&ch.to_string())).collect()
    }

    fn lines(text: &[&str]) -> Vec<Vec<Cell>> {
        text.iter().map(|line| self::line(line)).collect()
    }

    #[test]
    fn copy_state_moves_words_and_paragraphs() {
        let mut state = CopyState::new(
            lines(&["alpha beta", "second", "", "third block", "tail"]),
            4,
        );
        state.cursor = Pos { row: 0, col: 0 };

        state.move_cursor(Move::WordForward);
        assert_eq!(state.cursor, Pos { row: 0, col: 6 });
        state.move_cursor(Move::WordBackward);
        assert_eq!(state.cursor, Pos { row: 0, col: 0 });

        state.cursor = Pos { row: 4, col: 1 };
        state.move_cursor(Move::ParagraphBackward);
        assert_eq!(state.cursor, Pos { row: 1, col: 0 });
        state.move_cursor(Move::ParagraphForward);
        assert_eq!(state.cursor, Pos { row: 3, col: 0 });
    }

    #[test]
    fn copy_state_moves_top_bottom_and_pages() {
        let mut state = CopyState::new(lines(&["a", "b", "c", "d", "e", "f"]), 4);
        state.move_cursor(Move::Top);
        assert_eq!(state.cursor, Pos { row: 0, col: 0 });
        state.move_cursor(Move::PageDown);
        assert_eq!(state.cursor, Pos { row: 2, col: 0 });
        state.move_cursor(Move::PageUp);
        assert_eq!(state.cursor, Pos { row: 0, col: 0 });
        state.move_cursor(Move::Bottom);
        assert_eq!(state.cursor, Pos { row: 5, col: 1 });
    }

    #[test]
    fn selection_extracts_multiline_and_wide_text() {
        let mut rows = lines(&["hello world", "middle"]);
        rows.push(wide("界tail"));
        assert_eq!(
            extract_range(&rows, Pos { row: 0, col: 6 }, Pos { row: 2, col: 5 }),
            "world\nmiddle\n界tai"
        );
    }

    #[test]
    fn search_finds_and_cycles_matches() {
        let mut state = CopyState::new(lines(&["abc def abc", "def"]), 3);
        state.cursor = Pos { row: 0, col: 1 };
        assert!(state.search("def"));
        assert_eq!(state.cursor, Pos { row: 0, col: 4 });
        assert_eq!(
            find_matches(&state.lines, "abc"),
            vec![Pos { row: 0, col: 0 }, Pos { row: 0, col: 8 }]
        );
        assert!(state.search("abc"));
        assert_eq!(state.cursor, Pos { row: 0, col: 8 });
        assert!(state.next_match());
        assert_eq!(state.cursor, Pos { row: 0, col: 0 });
        assert!(state.prev_match());
        assert_eq!(state.cursor, Pos { row: 0, col: 8 });
    }
}

#[cfg(test)]
mod sidebar_tests {
    use super::*;

    #[test]
    fn sidebar_width_thresholds() {
        assert_eq!(sidebar_width_for(60), 0);
        assert_eq!(sidebar_width_for(79), 0);
        assert_eq!(sidebar_width_for(80), 20);
        assert_eq!(sidebar_width_for(99), 20);
        assert_eq!(sidebar_width_for(100), 30);
        assert_eq!(sidebar_width_for(200), 30);
    }

    #[test]
    fn effective_width_is_zero_when_toggled_off() {
        assert_eq!(effective_sidebar_width(200, false), 0);
        assert_eq!(effective_sidebar_width(200, true), 30);
        assert_eq!(effective_sidebar_width(60, true), 0);
    }

    #[test]
    fn pane_cols_reserve_sidebar_width() {
        assert_eq!(pane_cols_for(200, true), 170);
        assert_eq!(pane_cols_for(200, false), 200);
        assert_eq!(pane_cols_for(60, true), 60);
    }

    #[test]
    fn pane_rows_reserve_tab_strip_and_status_bar() {
        assert_eq!(pane_rows_for(24), 22);
        assert_eq!(pane_rows_for(2), 1);
        assert_eq!(pane_rows_for(1), 1);
        assert_eq!(pane_rows_for(0), 1);
    }

    #[test]
    fn format_since_renders_seconds_minutes_and_hours() {
        assert_eq!(format_since(0), "0s");
        assert_eq!(format_since(12_000), "12s");
        assert_eq!(format_since(252_000), "4m12s");
        assert_eq!(format_since(3_723_000), "1h02m");
    }

    #[test]
    fn agent_kind_label_covers_all_kinds() {
        assert_eq!(agent_kind_label(&AgentKind::Unknown), "?");
        assert_eq!(agent_kind_label(&AgentKind::Shell), "shell");
        assert_eq!(agent_kind_label(&AgentKind::Claude), "claude");
        assert_eq!(agent_kind_label(&AgentKind::Codex), "codex");
        assert_eq!(
            agent_kind_label(&AgentKind::Custom("mine".to_string())),
            "mine"
        );
    }

    #[test]
    fn unread_badge_hides_zero_counts() {
        assert_eq!(unread_badge(0, 0), "");
        assert_eq!(unread_badge(2, 0), "\u{2713}2");
        assert_eq!(unread_badge(0, 1), "\u{26d4}1");
        assert_eq!(unread_badge(2, 1), "\u{2713}2 \u{26d4}1");
    }

    #[test]
    fn notification_output_bytes_cover_osc9_and_bel() {
        assert_eq!(
            notification_output_bytes(&NotificationOutput {
                backend: NotifyBackend::Osc,
                body: "claude @ pane 1 — done (4m12s)".to_string(),
            }),
            b"\x1b]9;claude @ pane 1 \xe2\x80\x94 done (4m12s)\x07".to_vec()
        );
        assert_eq!(
            notification_output_bytes(&NotificationOutput {
                backend: NotifyBackend::Osc,
                body: "bad\x1b\ntext\x07".to_string(),
            }),
            b"\x1b]9;badtext\x07".to_vec()
        );
        assert_eq!(
            notification_output_bytes(&NotificationOutput {
                backend: NotifyBackend::Bell,
                body: String::new(),
            }),
            b"\x07".to_vec()
        );
    }

    fn sample_layout() -> LayoutView {
        let agent = muster_core::AgentInfo {
            kind: AgentKind::Claude,
            state: AgentState::Working,
            since_ms: 1_000,
        };
        LayoutView {
            session: "main".to_string(),
            tabs: vec![
                muster_proto::TabView {
                    id: muster_core::TabId::new(1),
                    title: "1".to_string(),
                    active: true,
                    panes: vec![muster_proto::PaneAgentView {
                        pane: PaneId::new(1),
                        agent: agent.clone(),
                    }],
                },
                muster_proto::TabView {
                    id: muster_core::TabId::new(2),
                    title: "2".to_string(),
                    active: false,
                    panes: vec![muster_proto::PaneAgentView {
                        pane: PaneId::new(2),
                        agent: agent.clone(),
                    }],
                },
            ],
            active: 0,
            panes: vec![muster_proto::PaneRect {
                pane: PaneId::new(1),
                rect: muster_core::Rect::new(0, 0, 80, 23),
                focused: true,
                agent,
                cwd: Some("/home/user/muster".to_string()),
            }],
            focused: PaneId::new(1),
            zoomed: None,
            unread_done: 0,
            unread_blocked: 0,
        }
    }

    #[test]
    fn tab_strip_pills_reflect_active_flag() {
        let layout = sample_layout();
        let pills = tab_strip_pills(&layout);
        assert_eq!(pills.len(), 2);
        assert_eq!(pills[0].label, " 1 ");
        assert!(pills[0].active);
        assert_eq!(pills[1].label, " 2 ");
        assert!(!pills[1].active);
    }

    #[test]
    fn sidebar_tab_entries_show_cwd_only_for_the_active_tab() {
        // `LayoutView.panes[].cwd` only ever describes the active tab's
        // panes, so only the active tab entry can carry a cwd line.
        let layout = sample_layout();
        let entries = sidebar_tab_entries(&layout);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].title, "1");
        assert!(entries[0].active);
        assert_eq!(entries[0].cwd_basename.as_deref(), Some("muster"));
        assert_eq!(entries[1].title, "2");
        assert!(!entries[1].active);
        assert_eq!(entries[1].cwd_basename, None);
    }

    #[test]
    fn focused_cwd_basename_is_none_without_a_cwd() {
        let mut layout = sample_layout();
        layout.panes[0].cwd = None;
        assert_eq!(focused_cwd_basename(&layout), None);
    }

    #[test]
    fn sidebar_agent_entries_flatten_all_tabs_in_order() {
        let layout = sample_layout();
        let entries = sidebar_agent_entries(&layout);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].pane, PaneId::new(1));
        assert_eq!(entries[1].pane, PaneId::new(2));
    }
}

#[cfg(test)]
mod diff_mode_tests {
    use super::*;
    use git2::{IndexAddOption, Repository, Signature};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::fs;

    fn key(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::empty())
    }

    fn commit_all(repo: &Repository, message: &str) {
        repo.config()
            .expect("config")
            .set_str("user.name", "muster test")
            .expect("name");
        repo.config()
            .expect("config")
            .set_str("user.email", "muster@example.invalid")
            .expect("email");
        let mut index = repo.index().expect("index");
        index
            .add_all(["*"], IndexAddOption::DEFAULT, None)
            .expect("add");
        index.write().expect("write index");
        let tree_id = index.write_tree().expect("tree");
        let tree = repo.find_tree(tree_id).expect("find tree");
        let sig = Signature::now("muster test", "muster@example.invalid").expect("sig");
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &[])
            .expect("commit");
    }

    #[test]
    fn standalone_diff_keys_open_navigate_and_close() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = Repository::init(tmp.path()).expect("init");
        let path = tmp.path().join("a.txt");
        fs::write(&path, "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n").expect("write base");
        commit_all(&repo, "base");
        fs::write(&path, "one\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\ntwelve\n").expect("write changed");

        let mut state =
            DiffState::open(tmp.path().to_path_buf(), DiffTarget::WorkingTree).expect("diff");
        assert!(!state.files.is_empty());
        assert_eq!(state.selected_hunk, 0);

        let (tx, _rx) = mpsc::channel();
        let mut running = true;
        handle_standalone_diff_key(key('n'), &mut state, &mut running, tx.clone())
            .expect("next hunk");
        assert!(state.selected_hunk > 0 || state.selected_file > 0);
        handle_standalone_diff_key(key('p'), &mut state, &mut running, tx.clone())
            .expect("prev hunk");
        assert_eq!(state.selected_hunk, 0);
        handle_standalone_diff_key(key('q'), &mut state, &mut running, tx).expect("quit");
        assert!(!running);
    }
}
