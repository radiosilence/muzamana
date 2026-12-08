//! The `--pick` checklist on a terminal: every file offered listed with its
//! size, ticked or not as [`Item::ticked`] says, to change before
//! confirming.
//!
//! [`Checklist`] holds the state and draws its lines; [`run`] drives it on
//! the terminal's alternate screen.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(not(unix))]
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::Stylize;
use crossterm::{cursor, execute, queue, terminal};

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::pick::Item;
use crate::units;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Toggle,
    /// Ticks everything, or unticks everything when all are ticked.
    All,
    Confirm,
    Cancel,
}

impl Key {
    #[cfg(not(unix))]
    pub fn from_event(k: KeyEvent) -> Option<Key> {
        if k.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        Some(match k.code {
            KeyCode::Char('c' | 'd') if ctrl => Key::Cancel,
            KeyCode::Up | KeyCode::Char('k') => Key::Up,
            KeyCode::Down | KeyCode::Char('j') => Key::Down,
            KeyCode::PageUp => Key::PageUp,
            KeyCode::PageDown => Key::PageDown,
            KeyCode::Home | KeyCode::Char('g') => Key::Home,
            KeyCode::End | KeyCode::Char('G') => Key::End,
            KeyCode::Char(' ') | KeyCode::Char('x') => Key::Toggle,
            KeyCode::Char('a') => Key::All,
            KeyCode::Enter => Key::Confirm,
            KeyCode::Esc | KeyCode::Char('q') => Key::Cancel,
            _ => return None,
        })
    }
}

/// Decodes the key at the start of `bytes` as a terminal in raw mode sends
/// it: the key, if it is one the checklist knows, and how many bytes it
/// took. `None` when `bytes` is empty or ends inside an escape sequence.
#[cfg(any(unix, test))]
fn decode(bytes: &[u8]) -> Option<(Option<Key>, usize)> {
    let key = match *bytes.first()? {
        0x1b => {
            if !matches!(bytes.get(1)?, b'[' | b'O') {
                return Some((Some(Key::Cancel), 1));
            }
            let end = 2 + bytes[2..].iter().position(|b| (0x40..=0x7e).contains(b))?;
            let params = &bytes[2..end];
            let key = match (bytes[end], params.split(|&b| b == b';').next()) {
                (b'A', _) => Some(Key::Up),
                (b'B', _) => Some(Key::Down),
                (b'H', _) => Some(Key::Home),
                (b'F', _) => Some(Key::End),
                (b'~', Some(b"1" | b"7")) => Some(Key::Home),
                (b'~', Some(b"4" | b"8")) => Some(Key::End),
                (b'~', Some(b"5")) => Some(Key::PageUp),
                (b'~', Some(b"6")) => Some(Key::PageDown),
                _ => None,
            };
            return Some((key, end + 1));
        }
        0x03 | 0x04 | b'q' => Key::Cancel,
        b'\r' | b'\n' => Key::Confirm,
        b'k' => Key::Up,
        b'j' => Key::Down,
        b'g' => Key::Home,
        b'G' => Key::End,
        b' ' | b'x' => Key::Toggle,
        b'a' => Key::All,
        _ => return Some((None, 1)),
    };
    Some((Some(key), 1))
}

/// How a checklist ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Done {
    /// Confirmed, with each item's tick.
    Confirmed(Vec<bool>),
    Cancelled,
}

pub struct Checklist {
    items: Vec<Item>,
    ticked: Vec<bool>,
    cursor: usize,
    /// The first item shown.
    top: usize,
}

impl Checklist {
    pub fn new(items: Vec<Item>) -> Checklist {
        let ticked = items.iter().map(|i| i.ticked).collect();
        Checklist {
            items,
            ticked,
            cursor: 0,
            top: 0,
        }
    }

    /// Acts on `key`, with `rows` items shown at once.
    pub fn press(&mut self, key: Key, rows: usize) -> Option<Done> {
        let last = self.items.len().saturating_sub(1);
        let page = rows.max(1);
        match key {
            Key::Up => self.cursor = self.cursor.saturating_sub(1),
            Key::Down => self.cursor = (self.cursor + 1).min(last),
            Key::PageUp => self.cursor = self.cursor.saturating_sub(page),
            Key::PageDown => self.cursor = (self.cursor + page).min(last),
            Key::Home => self.cursor = 0,
            Key::End => self.cursor = last,
            Key::Toggle => {
                if let Some(t) = self.ticked.get_mut(self.cursor) {
                    *t = !*t;
                }
                self.cursor = (self.cursor + 1).min(last);
            }
            Key::All => {
                let all = self.ticked.iter().all(|&t| t);
                self.ticked.fill(!all);
            }
            Key::Confirm => return Some(Done::Confirmed(self.ticked.clone())),
            Key::Cancel => return Some(Done::Cancelled),
        }
        self.scroll(rows);
        None
    }

    /// Keeps the cursor among the `rows` items shown.
    fn scroll(&mut self, rows: usize) {
        let rows = rows.max(1);
        if self.cursor < self.top {
            self.top = self.cursor;
        } else if self.cursor >= self.top + rows {
            self.top = self.cursor + 1 - rows;
        }
    }

    /// The ticked items' count and bytes.
    pub fn picked(&self) -> (usize, u64) {
        self.items
            .iter()
            .zip(&self.ticked)
            .filter(|(_, t)| **t)
            .fold((0, 0), |(n, b), (i, _)| (n + 1, b + i.size))
    }

    /// The items shown in `rows` rows: whether each is under the cursor,
    /// whether it is ticked, and the item.
    fn shown(&self, rows: usize) -> impl Iterator<Item = (bool, bool, &Item)> {
        self.items
            .iter()
            .zip(&self.ticked)
            .enumerate()
            .skip(self.top)
            .take(rows)
            .map(|(i, (item, t))| (i == self.cursor, *t, item))
    }

    fn draw(&mut self, out: &mut impl Write, width: usize, height: usize) -> io::Result<()> {
        let rows = rows(height);
        self.scroll(rows);
        queue!(out, cursor::MoveTo(0, 0))?;

        let (n, bytes) = self.picked();
        let count = format!("{n} of {} picked · {}", self.items.len(), units::bytes(bytes));
        let count = crate::ui::fit(&count, width.saturating_sub(13));
        write!(out, " {}  {}", "Pick files".bold(), count.dark_grey())?;
        end_line(out)?;

        // Cursor bar, tick, the gap before the size, the size and the
        // right margin.
        let name_width = width.saturating_sub(1 + 2 + 1 + 9 + 1).max(1);
        for (here, ticked, item) in self.shown(rows) {
            let bar = if here { "▌".cyan() } else { " ".reset() };
            let tick = if ticked { "● ".green() } else { "○ ".dark_grey() };
            let name = shorten(&printable(&item.path), name_width);
            let (dir, base) = name.rsplit_once('/').unwrap_or(("", &name));
            write!(out, "{bar}{tick}")?;
            if !dir.is_empty() {
                write!(out, "{}", format!("{dir}/").dark_grey())?;
            }
            let base = if here {
                base.bold()
            } else if ticked {
                base.reset()
            } else {
                base.dim()
            };
            let pad = name_width.saturating_sub(name.width());
            let size = format!("{:>9}", units::bytes(item.size));
            write!(out, "{base}{:pad$} {}", "", size.dark_grey())?;
            end_line(out)?;
        }

        let keys = [
            ("↑↓", "move"),
            ("space", "tick"),
            ("a", "all"),
            ("enter", "confirm"),
            ("esc", "cancel"),
        ];
        let mut used = 1;
        write!(out, " ")?;
        for (key, what) in keys {
            let w = key.width() + what.width() + 3;
            if used + w > width {
                break;
            }
            write!(out, "{} {}  ", key.bold(), what.dark_grey())?;
            used += w;
        }
        if self.items.len() > rows {
            let at = format!("{}/{}", self.cursor + 1, self.items.len());
            if let Some(gap) = width.checked_sub(used + at.len() + 1) {
                write!(out, "{:gap$}{}", "", at.dark_grey())?;
            }
        }
        queue!(out, terminal::Clear(terminal::ClearType::FromCursorDown))?;
        out.flush()
    }
}

/// Ends a line, clearing only what follows it on the terminal, so a
/// redraw does not flash.
fn end_line(out: &mut impl Write) -> io::Result<()> {
    queue!(out, terminal::Clear(terminal::ClearType::UntilNewLine))?;
    write!(out, "\r\n")
}

/// Item rows shown on a terminal `height` rows high: all but the title and
/// the keys.
fn rows(height: usize) -> usize {
    height.saturating_sub(2).max(1)
}

/// `path` in at most `width` columns. Its directory, the same for most
/// rows, goes first, then the end of the name, which in a torrent is
/// mostly release tags; the extension stays.
fn shorten(path: &str, width: usize) -> String {
    if path.width() <= width {
        return path.to_owned();
    }
    let (dir, name) = match path.rsplit_once('/') {
        Some((_, name)) => ("…/", name),
        None => ("", path),
    };
    let width = width.saturating_sub(dir.width());
    if name.width() <= width {
        return format!("{dir}{name}");
    }
    let tail_width = 8.min(width / 3);
    let mut tail = Vec::new();
    let mut w = 0;
    for c in name.chars().rev() {
        w += c.width().unwrap_or(0);
        if w > tail_width {
            break;
        }
        tail.push(c);
    }
    let tail: String = tail.into_iter().rev().collect();
    let head = crate::ui::fit(name, width.saturating_sub(1 + tail.width()));
    format!("{dir}{head}…{tail}")
}

/// `s` with control characters, which a torrent's names may carry, shown
/// as `?` rather than sent to the terminal.
fn printable(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

/// Puts the terminal back however the checklist ends.
struct Screen;

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(io::stderr(), cursor::Show, terminal::LeaveAlternateScreen);
    }
}

/// Shows `items` as a checklist on the terminal until it is confirmed,
/// answering with the ticks, or cancelled, answering `None`. If the
/// terminal cannot show it, every item is taken. Setting `stop`
/// cancels it too, as when mza is told to stop.
pub fn run(items: Vec<Item>, stop: &AtomicBool) -> io::Result<Option<Vec<bool>>> {
    let mut list = Checklist::new(items);
    let mut err = io::stderr();
    let _screen = Screen;
    // A terminal that refuses the checklist takes every match, as mza
    // does where there is no terminal.
    if execute!(err, terminal::EnterAlternateScreen, cursor::Hide).is_err() || terminal::enable_raw_mode().is_err() {
        return Ok(Some(vec![true; list.items.len()]));
    }
    let mut keys = Keys::default();
    loop {
        // A terminal that reports no size is taken as the usual one.
        let size = || match terminal::size() {
            Ok((w, h)) if w > 0 && h > 0 => (w, h),
            _ => (80, 24),
        };
        let (w, h) = size();
        let (width, height) = ((w as usize).max(20), (h as usize).max(3));
        list.draw(&mut err, width, height)?;
        let key = loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            match keys.next(Duration::from_millis(100))? {
                Input::Key(key) => break Some(key),
                Input::Gone => return Ok(None),
                Input::None if size() != (w, h) => break None,
                Input::None => {}
            }
        };
        let Some(key) = key else {
            continue;
        };
        match list.press(key, rows(height)) {
            Some(Done::Confirmed(ticks)) => return Ok(Some(ticks)),
            Some(Done::Cancelled) => return Ok(None),
            None => {}
        }
    }
}

enum Input {
    Key(Key),
    None,
    /// The terminal hung up: closed, or its session ended.
    Gone,
}

/// Keys read from stdin. They are read and decoded here rather than by
/// crossterm, whose reader retries a read that keeps failing on a terminal
/// that has hung up, for ever.
#[cfg(unix)]
#[derive(Default)]
struct Keys {
    /// Bytes read but not yet decoded: the rest of a read that carried
    /// several keys, or the start of an escape sequence.
    pending: Vec<u8>,
}

#[cfg(unix)]
impl Keys {
    /// Waits up to `timeout` for a key.
    fn next(&mut self, timeout: Duration) -> io::Result<Input> {
        loop {
            if let Some((key, n)) = decode(&self.pending) {
                self.pending.drain(..n);
                match key {
                    Some(key) => return Ok(Input::Key(key)),
                    None => continue,
                }
            }
            // An escape byte with nothing after it soon is the escape key.
            let wait = if self.pending.is_empty() {
                timeout
            } else {
                Duration::from_millis(50)
            };
            match self.read(wait)? {
                Some(true) => {}
                Some(false) if self.pending.is_empty() => return Ok(Input::None),
                Some(false) => {
                    self.pending.remove(0);
                    return Ok(Input::Key(Key::Cancel));
                }
                None => return Ok(Input::Gone),
            }
        }
    }

    /// Reads what stdin has within `wait`: whether it had anything, or
    /// `None` when the terminal has hung up.
    fn read(&mut self, wait: Duration) -> io::Result<Option<bool>> {
        let mut fd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = libc::c_int::try_from(wait.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: one valid pollfd, and its count.
        if unsafe { libc::poll(&mut fd, 1, ms) } < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(Some(false))
            } else {
                Err(e)
            };
        }
        if fd.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            return Ok(None);
        }
        // A hangup still lets what was typed before it be read; the read
        // after that finds the end.
        if fd.revents & (libc::POLLIN | libc::POLLHUP) == 0 {
            return Ok(Some(false));
        }
        let mut buf = [0u8; 256];
        // SAFETY: a buffer of the length given, which the read fills.
        let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
        match usize::try_from(n) {
            Ok(0) => Ok(None),
            Ok(n) => {
                self.pending.extend_from_slice(&buf[..n]);
                Ok(Some(true))
            }
            Err(_) => {
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => Ok(Some(false)),
                    _ => Ok(None),
                }
            }
        }
    }
}

#[cfg(not(unix))]
#[derive(Default)]
struct Keys;

#[cfg(not(unix))]
impl Keys {
    fn next(&mut self, timeout: Duration) -> io::Result<Input> {
        if !event::poll(timeout)? {
            return Ok(Input::None);
        }
        Ok(match event::read()? {
            Event::Key(k) => Key::from_event(k).map_or(Input::None, Input::Key),
            _ => Input::None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(n: usize) -> Checklist {
        Checklist::new(
            (0..n)
                .map(|i| Item {
                    path: format!("f{i}"),
                    size: 1000,
                    ticked: true,
                })
                .collect(),
        )
    }

    #[test]
    fn items_start_as_ticked_as_given() {
        let mut l = list(3);
        assert_eq!(l.picked(), (3, 3000));
        assert_eq!(l.press(Key::Confirm, 10), Some(Done::Confirmed(vec![true; 3])));
    }

    #[test]
    fn unticking_and_moving() {
        let mut l = list(3);
        l.press(Key::Down, 10);
        l.press(Key::Toggle, 10);
        l.press(Key::Up, 10);
        l.press(Key::Up, 10);
        assert_eq!(l.picked(), (2, 2000));
        l.press(Key::End, 10);
        l.press(Key::Down, 10);
        l.press(Key::Toggle, 10);
        assert_eq!(
            l.press(Key::Confirm, 10),
            Some(Done::Confirmed(vec![true, false, false]))
        );
    }

    #[test]
    fn toggling_moves_down_to_untick_a_block() {
        let mut l = list(4);
        l.press(Key::Down, 10);
        l.press(Key::Toggle, 10);
        l.press(Key::Toggle, 10);
        l.press(Key::Toggle, 10);
        l.press(Key::Toggle, 10);
        assert_eq!(
            l.press(Key::Confirm, 10),
            Some(Done::Confirmed(vec![true, false, false, true]))
        );
    }

    #[test]
    fn all_flips_every_tick() {
        let mut l = list(3);
        l.press(Key::All, 10);
        assert_eq!(l.picked(), (0, 0));
        l.press(Key::Toggle, 10);
        l.press(Key::All, 10);
        assert_eq!(l.picked(), (3, 3000));
    }

    #[test]
    fn cancelling() {
        assert_eq!(list(2).press(Key::Cancel, 10), Some(Done::Cancelled));
        assert_eq!(decode(b"\x03"), Some((Some(Key::Cancel), 1)));
        assert_eq!(decode(b"c"), Some((None, 1)));
    }

    /// Every key in `bytes`, as a terminal in raw mode sends them.
    fn keys(mut bytes: &[u8]) -> Vec<Option<Key>> {
        let mut out = Vec::new();
        while let Some((key, n)) = decode(bytes) {
            out.push(key);
            bytes = &bytes[n..];
        }
        assert!(bytes.is_empty(), "left undecoded: {bytes:?}");
        out
    }

    #[test]
    fn keys_are_decoded_as_terminals_send_them() {
        use Key::*;
        assert_eq!(
            keys(b"\x1b[A\x1bOB\x1b[5~\x1b[6~\x1b[H\x1b[4~\x1b[1;5A x\r"),
            [Up, Down, PageUp, PageDown, Home, End, Up, Toggle, Toggle, Confirm].map(Some)
        );
        assert_eq!(keys(b"\x1b[2~"), [None]);
        assert_eq!(keys("\u{e9}".as_bytes()), [None, None]);
        assert_eq!(keys(b"\x1bq"), [Some(Cancel), Some(Cancel)]);
    }

    #[test]
    fn an_escape_sequence_cut_short_waits_for_the_rest() {
        assert_eq!(decode(b"\x1b"), None);
        assert_eq!(decode(b"\x1b[1;5"), None);
    }

    #[test]
    fn control_characters_are_not_drawn() {
        let mut l = Checklist::new(vec![Item {
            path: "a\x1b[2Jb\n".into(),
            size: 1,
            ticked: true,
        }]);
        let mut out = Vec::new();
        l.draw(&mut out, 80, 24).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("a?[2Jb?") && !out.contains("\x1b[2J"));
    }

    #[test]
    fn nothing_drawn_is_wider_than_the_terminal() {
        let mut l = list(30);
        for width in [20, 22, 40, 56, 80] {
            let mut out = Vec::new();
            l.draw(&mut out, width, 10).unwrap();
            let text = String::from_utf8(out).unwrap();
            // Without the escape sequences, each line as it shows.
            let plain = text
                .split('\x1b')
                .enumerate()
                .map(|(i, part)| {
                    if i == 0 {
                        part
                    } else {
                        part.trim_start_matches(|c: char| !c.is_ascii_alphabetic())
                            .get(1..)
                            .unwrap_or("")
                    }
                })
                .collect::<String>();
            for line in plain.split("\r\n") {
                assert!(line.width() <= width, "{line:?} is wider than {width}");
            }
        }
    }

    #[test]
    fn the_window_follows_the_cursor() {
        let mut l = list(10);
        assert_eq!(l.shown(3).count(), 3);
        l.press(Key::PageDown, 3);
        l.press(Key::Down, 3);
        let shown: Vec<_> = l.shown(3).map(|(here, _, i)| (here, i.path.as_str())).collect();
        assert_eq!(shown, [(false, "f2"), (false, "f3"), (true, "f4")]);
        l.press(Key::Home, 3);
        assert!(l.shown(3).next().unwrap().0);
    }

    #[test]
    fn long_names_lose_their_directory_then_their_end() {
        let path = "Show/Person_of_Interest_S03E01_x265_1080p_BluRay.mkv";
        assert_eq!(shorten(path, 60), path);
        assert_eq!(shorten(path, 50), "…/Person_of_Interest_S03E01_x265_1080p_BluRay.mkv");
        let short = shorten(path, 32);
        assert_eq!(short.width(), 32);
        assert_eq!(short, "…/Person_of_Interest_S0…uRay.mkv");
    }
}
