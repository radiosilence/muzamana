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

    /// The item lines shown in `rows` rows, without colour: the cursor's
    /// marker, the tick, the size and the path.
    pub fn lines(&self, rows: usize) -> Vec<(bool, String)> {
        self.items
            .iter()
            .zip(&self.ticked)
            .enumerate()
            .skip(self.top)
            .take(rows)
            .map(|(i, (item, t))| {
                let here = i == self.cursor;
                let line = format!(
                    "{} [{}] {:>9}  {}",
                    if here { '>' } else { ' ' },
                    if *t { 'x' } else { ' ' },
                    units::bytes(item.size),
                    printable(&item.path)
                );
                (here, line)
            })
            .collect()
    }

    fn draw(&mut self, out: &mut impl Write, width: usize, height: usize) -> io::Result<()> {
        let rows = height.saturating_sub(3).max(1);
        self.scroll(rows);
        queue!(out, cursor::MoveTo(0, 0), terminal::Clear(terminal::ClearType::All))?;
        let head = "pick files   space: tick   a: all   enter: confirm   q: cancel";
        write!(out, "{}\r\n", crate::ui::fit(head, width).bold())?;
        for (here, line) in self.lines(rows) {
            let line = crate::ui::fit(&line, width);
            if here {
                write!(out, "{}\r\n", line.reverse())?;
            } else {
                write!(out, "{line}\r\n")?;
            }
        }
        let (n, bytes) = self.picked();
        let foot = format!("{n} of {} picked, {}", self.items.len(), units::bytes(bytes));
        queue!(out, cursor::MoveTo(0, (height.saturating_sub(1)) as u16))?;
        write!(out, "{}", crate::ui::fit(&foot, width).dark_grey())?;
        out.flush()
    }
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
        let (width, height) = ((w as usize).max(20), (h as usize).max(4));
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
        match list.press(key, height.saturating_sub(3).max(1)) {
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
        let l = Checklist::new(vec![Item {
            path: "a\x1b[2Jb\n".into(),
            size: 1,
            ticked: true,
        }]);
        assert!(l.lines(1)[0].1.ends_with("a?[2Jb?"));
    }

    #[test]
    fn the_window_follows_the_cursor() {
        let mut l = list(10);
        assert_eq!(l.lines(3).len(), 3);
        l.press(Key::PageDown, 3);
        l.press(Key::Down, 3);
        let shown: Vec<String> = l.lines(3).into_iter().map(|(_, s)| s).collect();
        assert!(shown[0].ends_with("f2") && shown[2].starts_with("> [x]") && shown[2].ends_with("f4"));
        l.press(Key::Home, 3);
        assert!(l.lines(3)[0].0);
    }
}
