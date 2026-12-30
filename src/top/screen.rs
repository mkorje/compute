//! The terminal: raw input, its size, and drawing whole lines at a time.
use std::ffi::{c_int, c_ulong};
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

/// The C library's struct termios, which is the same on every architecture
/// that runs NixOS.
#[repr(C)]
#[derive(Clone, Copy)]
struct Termios {
    flags: [u32; 4],
    line: u8,
    control: [u8; 32],
    speed: [u32; 2],
}

#[repr(C)]
#[derive(Default)]
struct Size {
    rows: u16,
    columns: u16,
    pixels: [u16; 2],
}

unsafe extern "C" {
    fn tcgetattr(fd: c_int, out: *mut Termios) -> c_int;
    fn tcsetattr(fd: c_int, when: c_int, attributes: *const Termios) -> c_int;
    fn cfmakeraw(attributes: *mut Termios);
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn signal(number: c_int, handler: extern "C" fn(c_int)) -> usize;
}

const TCSAFLUSH: c_int = 2;
const TIOCGWINSZ: c_ulong = 0x5413;
const SIGHUP: c_int = 1;
const SIGINT: c_int = 2;
const SIGTERM: c_int = 15;

static ENDED: AtomicBool = AtomicBool::new(false);

extern "C" fn end(_: c_int) {
    ENDED.store(true, Ordering::Relaxed);
}

/// Whether a signal asked this process to end, so that it can leave the
/// terminal as it was.
pub fn ended() -> bool {
    ENDED.load(Ordering::Relaxed)
}

/// The terminal while `compute top` has it. Dropping this gives it back.
pub struct Screen {
    before: Termios,
    colors: bool,
}

impl Screen {
    pub fn open() -> io::Result<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            let why = "compute top needs a terminal, so use compute status or compute counts";
            return Err(io::Error::other(why));
        }
        let mut before = std::mem::MaybeUninit::<Termios>::zeroed();
        // SAFETY: Termios has the C library's layout, and the pointer is live.
        if unsafe { tcgetattr(0, before.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: tcgetattr has filled it.
        let before = unsafe { before.assume_init() };
        let mut raw = before;
        for number in [SIGHUP, SIGINT, SIGTERM] {
            // SAFETY: the handler only stores to an atomic.
            unsafe { signal(number, end) };
        }
        // SAFETY: both calls get a live, filled Termios.
        unsafe { cfmakeraw(&mut raw) };
        if unsafe { tcsetattr(0, TCSAFLUSH, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let screen = Self {
            before,
            colors: std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
        };
        // The alternate screen keeps what the terminal showed before. Without
        // wrapping, a character that is wider than thought moves no line.
        print!("\x1b[?1049h\x1b[?25l\x1b[?7l");
        io::stdout().flush()?;
        Ok(screen)
    }

    /// The number of columns and rows.
    pub fn size() -> (usize, usize) {
        let mut size = Size::default();
        // SAFETY: the request fills a struct winsize.
        if unsafe { ioctl(1, TIOCGWINSZ, &mut size) } != 0 || size.rows == 0 || size.columns == 0 {
            return (80, 24);
        }
        (size.columns.into(), size.rows.into())
    }

    pub fn draw(&self, lines: &[Line], width: usize) -> io::Result<()> {
        // The terminal shows the whole frame at once, where it can.
        let mut out = String::from("\x1b[?2026h\x1b[H");
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                out += "\r\n";
            }
            // Before the text, since the cursor stays on the last column of a
            // full line and would erase it.
            out += "\x1b[K";
            out += &line.render(width, self.colors);
        }
        out += "\x1b[?2026l";
        let mut stdout = io::stdout().lock();
        stdout.write_all(out.as_bytes())?;
        stdout.flush()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        print!("\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
        // SAFETY: tcgetattr filled it.
        unsafe { tcsetattr(0, TCSAFLUSH, &self.before) };
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Style {
    #[default]
    Plain,
    Dim,
    Bold,
    Good,
    Warn,
    Bad,
    Accent,
}

impl Style {
    fn code(self) -> &'static str {
        match self {
            Style::Plain => "",
            Style::Dim => "\x1b[2m",
            Style::Bold => "\x1b[1m",
            Style::Good => "\x1b[32m",
            Style::Warn => "\x1b[33m",
            Style::Bad => "\x1b[31m",
            Style::Accent => "\x1b[36m",
        }
    }

    /// Whether it needs no color, and so stays with NO_COLOR.
    fn weight(self) -> bool {
        matches!(self, Style::Dim | Style::Bold)
    }
}

/// A line of text in several styles.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Line {
    pub parts: Vec<(Style, String)>,
    /// Whether the line stands out as the selected one.
    pub selected: bool,
}

impl Line {
    pub fn add(mut self, style: Style, text: impl Into<String>) -> Self {
        self.parts.push((style, text.into()));
        self
    }

    #[cfg(test)]
    pub fn text(&self) -> String {
        self.parts.iter().map(|(_, text)| &text[..]).collect()
    }

    fn render(&self, width: usize, colors: bool) -> String {
        let mut out = String::new();
        let mut left = width;
        for (style, text) in &self.parts {
            let text = cut(text, left);
            left -= columns(&text);
            let code = if colors || style.weight() {
                style.code()
            } else {
                ""
            };
            let reverse = if self.selected { "\x1b[7m" } else { "" };
            out += &format!("{reverse}{code}{text}\x1b[0m");
        }
        if self.selected {
            out += &format!("\x1b[7m{}\x1b[0m", " ".repeat(left));
        }
        out
    }
}

/// Whether C could change how the rest of the screen looks, as control
/// characters and those that turn the direction of text around do.
pub fn hidden(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// How many columns C takes.
fn wide(c: char) -> usize {
    match c as u32 {
        0..0x20 | 0x7f..0xa0 => 0,
        // Combining marks, joiners and variation selectors.
        0x300..0x370 | 0x200b..0x2010 | 0x2028..0x202f | 0x2060..0x2070 | 0xfe00..0xfe10 => 0,
        0xfeff => 0,
        0x1100..0x1160
        | 0x231a..=0x231b
        | 0x23e9..=0x23ec
        | 0x23f0
        | 0x23f3
        | 0x25fd..=0x25fe
        | 0x2614..=0x2615
        | 0x2648..=0x2653
        | 0x267f
        | 0x2693
        | 0x26a1
        | 0x26aa..=0x26ab
        | 0x26bd..=0x26be
        | 0x26c4..=0x26c5
        | 0x26ce
        | 0x26d4
        | 0x26ea
        | 0x26f2..=0x26f3
        | 0x26f5
        | 0x26fa
        | 0x26fd
        | 0x2705
        | 0x270a..=0x270b
        | 0x2728
        | 0x274c
        | 0x274e
        | 0x2753..=0x2755
        | 0x2757
        | 0x2795..=0x2797
        | 0x27b0
        | 0x27bf
        | 0x2b1b..=0x2b1c
        | 0x2b50
        | 0x2b55
        | 0x2e80..0xa4d0
        | 0xac00..0xd7a4
        | 0xf900..0xfb00
        | 0xfe30..0xfe70
        | 0xff00..0xff61
        | 0xffe0..0xffe7
        | 0x1f300..0x1f650
        | 0x1f680..0x1f700
        | 0x1f900..0x1fb00
        | 0x20000..0x40000 => 2,
        _ => 1,
    }
}

/// How many columns TEXT takes.
pub fn columns(text: &str) -> usize {
    text.chars().map(wide).sum()
}

/// As much of TEXT as fits in WIDTH columns, with a mark if some is missing,
/// and without anything a terminal would act on.
pub fn cut(text: &str, width: usize) -> String {
    let text = || text.chars().filter(|c| !hidden(*c));
    if text().map(wide).sum::<usize>() <= width {
        return text().collect();
    }
    let mut out = String::new();
    let mut left = width.saturating_sub(1);
    for c in text() {
        if wide(c) > left {
            break;
        }
        left -= wide(c);
        out.push(c);
    }
    if width > 0 {
        out.push('…');
    }
    out
}

/// TEXT in exactly WIDTH columns, at the left.
pub fn left(text: &str, width: usize) -> String {
    let text = cut(text, width);
    let gap = width - columns(&text);
    text + &" ".repeat(gap)
}

/// The same at the right.
pub fn right(text: &str, width: usize) -> String {
    let text = cut(text, width);
    " ".repeat(width - columns(&text)) + &text
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Key {
    Char(char),
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Escape,
}

/// The keys in what a terminal sent at once. An escape sequence begins like
/// the escape key, which comes alone.
pub fn keys(input: &[u8]) -> Vec<Key> {
    let text = String::from_utf8_lossy(input);
    let mut rest = &text[..];
    let mut keys = Vec::new();
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if c != '\x1b' {
            keys.push(match c {
                '\r' | '\n' => Key::Enter,
                // Raw input turns the usual keys for this into characters.
                '\x03' | '\x04' => Key::Char('q'),
                c => Key::Char(c),
            });
            continue;
        }
        let Some(sequence) = rest.strip_prefix(['[', 'O']) else {
            keys.push(Key::Escape);
            continue;
        };
        let end = sequence.find(|c: char| ('@'..='~').contains(&c));
        let Some(end) = end else { break };
        let key = match &sequence[..=end] {
            "A" => Some(Key::Up),
            "B" => Some(Key::Down),
            "H" | "1~" | "7~" => Some(Key::Home),
            "F" | "4~" | "8~" => Some(Key::End),
            "5~" => Some(Key::PageUp),
            "6~" => Some(Key::PageDown),
            _ => None,
        };
        keys.extend(key);
        rest = &sequence[end + 1..];
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_fits_its_columns() {
        assert_eq!(left("abc", 5), "abc  ");
        assert_eq!(right("abc", 5), "  abc");
        assert_eq!(left("abcdef", 4), "abc…");
        // Wide characters are never cut in half.
        assert_eq!(left("日本語", 4), "日… ");
        assert_eq!(columns("e\u{301}日"), 3);
        assert_eq!(cut("✅ done \u{202e}x", 9), "✅ done x");
        assert_eq!(cut("a\x1b[2Jb", 9), "a[2Jb");
        assert_eq!(cut("abc", 0), "");
    }

    #[test]
    fn a_line_ends_at_the_edge() {
        let line = Line::default()
            .add(Style::Good, "running")
            .add(Style::Plain, " simulation");
        assert_eq!(line.text(), "running simulation");
        assert_eq!(line.render(10, true), "\x1b[32mrunning\x1b[0m s…\x1b[0m");
        let mut line = Line::default().add(Style::Bad, "ab");
        line.selected = true;
        assert_eq!(line.render(3, false), "\x1b[7mab\x1b[0m\x1b[7m \x1b[0m");
    }

    #[test]
    fn terminals_send_sequences_for_some_keys() {
        use Key::*;
        assert_eq!(keys(b"q"), [Char('q')]);
        assert_eq!(keys(b"\x1b"), [Escape]);
        assert_eq!(
            keys(b"\x1b[A\x1bOBj\x1b[5~\x1b[1;5C\r"),
            [Up, Down, Char('j'), PageUp, Enter]
        );
        assert_eq!(keys(b"\x03"), [Char('q')]);
        assert_eq!(keys("é".as_bytes()), [Char('é')]);
    }
}
