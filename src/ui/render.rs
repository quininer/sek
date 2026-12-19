use std::{ fmt, cmp };
use std::io::{ self, Write };
use crossterm::{ queue, cursor, style, terminal };
use crate::util::RefWriter;
use crate::util::arena::{ Id, ArenaMap };
use crate::editor::Mode;
use crate::editor::flow::{ Flow, cell };
use crate::shell::Shell;
use super::layout::{ self, Layout };


pub struct Renderer<T: TermTarget> {
    pub size: (u16, u16),
    pub term: T,
    current: layout::Point,
    max_y: u16,
    // the row a command echo starts after, which is below what was typed
    echo: u16,
    queue: Vec<(Id<layout::Node>, Layout)>,
    cursor_bar: Option<bool>,
}

pub trait TermTarget {
    type Writer: io::Write;

    fn access(&self) -> Self::Writer;
}

#[derive(Debug, Clone, Copy)]
pub struct ElementImpl {
    pub measure: MeasureMethod<Shell>,
    pub render: RenderMethod<Shell, anyhow::Error>
}

type MeasureMethod<State> = fn(&State, (u16, u16)) -> Option<layout::Measure>;
type RenderMethod<State, Error> = fn(
    &State,
    &Layout,
    &mut layout::Point,
    RefWriter<'_>
) -> Result<(), Error>;

/// moves the cursor from one place of this frame to another, in the rows this
/// frame owns
fn move_to<W: io::Write>(term: &mut W, src: &mut layout::Point, max_y: u16, dst: layout::Point)
    -> io::Result<()>
{
    if *src != dst {
        let diff = src.y.abs_diff(dst.y);
        if diff != 0 {
            match src.y > dst.y {
                true => queue!(term, cursor::MoveToPreviousLine(diff))?,
                false if dst.y > max_y =>
                    queue!(term, style::Print(Fill('\n', diff.into())))?,
                false => queue!(term, cursor::MoveToNextLine(diff))?
            }
        }

        if diff != 0 || src.x != dst.x {
            queue!(term, cursor::MoveToColumn(dst.x))?;
        }

        *src = dst;
    }

    Ok(())
}

impl<T> Renderer<T>
where
    T: TermTarget
{
    pub fn new(size: (u16, u16), term: T) -> Self {
        Renderer {
            size, term,
            current: layout::Point { x: 0, y: 0 },
            max_y: 0,
            echo: 0,
            queue: Vec::new(),
            cursor_bar: None,
        }
    }

    pub fn new_line(&mut self, with_message: &dyn fmt::Display) -> io::Result<()> {
        let mut term = self.term.access();

        // what was drawn above stays as the echo of the command, so this starts
        // below the input and not at the cursor
        move_to(&mut term, &mut self.current, self.max_y,
            layout::Point { x: 0, y: self.echo })?;

        queue!(term,
            style::Print("\r\n"),
            terminal::Clear(terminal::ClearType::FromCursorDown),
            style::Print(with_message),
        )?;

        self.max_y = 0;
        self.cursor_bar = None;
        self.current = layout::Point {
            x: 0,
            y: 0
        };

        term.flush()
    }

    pub fn reset_cursor_style(&mut self) -> io::Result<()> {
        self.cursor_bar = None;

        let mut term = self.term.access();
        queue!(term, cursor::SetCursorStyle::DefaultUserShape)?;
        term.flush()
    }

    pub fn render(&mut self, table: &ArenaMap<layout::Node, ElementImpl>, shell: &Shell)
        -> anyhow::Result<()>
    {
        let space = RenderSpace {
            shell, table
        };

        let mut cursor = None;
        self.queue.clear();
        shell.as_ref().layout(&space, self.size, &mut cursor, &mut self.queue);
        self.queue.sort_by_key(|(_, layout)| (layout.range.start.y, layout.range.start.x));

        let mut term = self.term.access();
        queue!(term, terminal::EnableLineWrap)?;
        let mut clear = Some(());

        let mut bottom = 0;
        let mut block = None;
        self.echo = 0;

        for (id, layout) in &self.queue {
            let id = *id;
            let Some(vtable) = table.get(id)
                else { continue };

            let mut start = layout.range.start;

            // a block below cannot be drawn over the rows the block above used,
            // which a leaf may exceed; elements sharing a row keep their place
            if !matches!(block, Some(y) if y == start.y) {
                block = Some(start.y);
                start.y = cmp::max(start.y, bottom);
            }

            move_to(&mut term, &mut self.current, self.max_y, start)?;

            if clear.take().is_some() {
                queue!(term, terminal::Clear(terminal::ClearType::FromCursorDown))?;
            }

            (vtable.render)(shell, layout, &mut self.current, RefWriter(&mut term))?;
            self.max_y = cmp::max(self.max_y, self.current.y);
            bottom = cmp::max(bottom, self.current.y + 1);

            if id == shell.editor.ui.insert_line {
                self.echo = self.current.y;
            }
        }

        if let Some(cursor) = cursor {
            let editor = &shell.editor;
            let bar = matches!(editor.mode, Mode::Insert) || !editor.command.is_empty();

            if self.cursor_bar != Some(bar) {
                self.cursor_bar = Some(bar);

                queue!(term, if bar {
                    cursor::SetCursorStyle::SteadyBar
                } else {
                    cursor::SetCursorStyle::SteadyBlock
                })?;
            }

            queue!(term, cursor::Show)?;
            move_to(&mut term, &mut self.current, self.max_y, cursor)?;
        } else {
            queue!(term, cursor::Hide)?;
        }

        term.flush()?;

        Ok(())
    }
}

impl<T: TermTarget> Drop for Renderer<T> {
    fn drop(&mut self) {
        let _ = self.reset_cursor_style();
    }
}

struct RenderSpace<'a> {
    shell: &'a Shell,
    table: &'a ArenaMap<layout::Node, ElementImpl>
}

impl layout::Space for RenderSpace<'_> {
    fn measure(&self, leaf: Id<layout::Node>, avail: (u16, u16)) -> Option<layout::Measure> {
        let vtable = self.table.get(leaf)?;
        (vtable.measure)(self.shell, avail)
    }
}

pub struct Fill(pub char, pub usize);

impl fmt::Display for Fill {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use std::fmt::Write;
        
        for _ in 0..self.1 {
            f.write_char(self.0)?;
        }

        Ok(())
    }
}

pub struct LimitAndFill<T>(pub T, pub Option<char>, pub usize);

impl<T> fmt::Display for LimitAndFill<T>
where
    T: Clone + Iterator<Item = char>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use std::fmt::Write;
        use unicode_width::UnicodeWidthChar;

        let LimitAndFill(s, c, len) = self;
        let mut len = *len;

        for c in s.clone() {
            let width = c.width().unwrap_or_default();

            match len.checked_sub(width) {
                Some(rem) => len = rem,
                None => break
            }

            f.write_char(c)?;
        }

        if let Some(c) = c {
            for _ in 0..len {
                f.write_char(*c)?;
            }
        }
        
        Ok(())
    }
}

/// Strips hidden and control characters, without cutting or filling
pub struct Visible<T>(pub T);

impl<T> fmt::Display for Visible<T>
where
    T: Clone + Iterator<Item = char>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use std::fmt::Write;

        for c in self.0.clone() {
            if let Some(c) = visible(c) {
                f.write_char(c)?;
            }
        }

        Ok(())
    }
}

pub fn visible(c: char) -> Option<char> {
    fn is_hidden(c: char) -> bool {
        matches!(c as u32,
            0xad | 0x61c | 0x180e
            | 0x200b..=0x200f
            | 0x202a..=0x202e
            | 0x2060..=0x2064
            | 0x2066..=0x206f
            | 0xfeff
            | 0xfff9..=0xfffb)
    }

    if is_hidden(c) {
        None
    } else if c.is_control() {
        Some('\u{FFFD}')
    } else {
        Some(c)
    }
}

pub fn visible_width(text: &str) -> usize {
    use unicode_width::UnicodeWidthChar;

    text.chars()
        .filter_map(visible)
        .map(|c| c.width().unwrap_or_default())
        .sum()
}

/// Prompts are the one thing that is cut rather than wrapped, so measuring and
/// clipping share this one walk.
pub fn prompt_fit(text: &str, limit: usize) -> (usize, String) {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cells: usize = 0;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let len = escape_len(&bytes[i..]);
            out.push_str(&text[i..i + len]);
            i += len;
            continue;
        }

        let c = text[i..].chars().next().unwrap();
        i += c.len_utf8();

        let drawn = visible(c).unwrap_or(c);
        let width = usize::from(cell(drawn));
        let start = cells;
        cells += width;

        if start < limit {
            out.push(drawn);
        }
    }

    (cells, out)
}

fn escape_len(bytes: &[u8]) -> usize {
    match bytes[1..].first() {
        // CSI, whose parameters and final byte are all ascii
        Some(b'[') => {
            let mut i = 2;
            while let Some(&byte) = bytes.get(i) {
                i += 1;
                if (0x40..=0x7e).contains(&byte) {
                    return i;
                }
            }
            i
        },
        // a string sequence, ended by BEL or ST
        Some(b']' | b'P' | b'^' | b'_') => {
            let mut i = 2;
            while let Some(&byte) = bytes.get(i) {
                i += 1;
                if byte == 0x07 {
                    return i;
                }
                if byte == 0x1b {
                    return i + usize::from(bytes.get(i) == Some(&b'\\'));
                }
            }
            i
        },
        _ => cmp::min(2, bytes.len()),
    }
}

/// Draws text while keeping account of where the terminal cursor ends up, so that
/// the rows an element measured and the rows it paints are one number. Nothing
/// is cut here; `flow::cell` counts what this writes.
pub struct TermFlowWriter<'a, W> {
    term: &'a mut W,
    pub flow: Flow,
    width: u16,
    escape: Escape,
    utf8: [u8; 4],
    utf8_len: usize,
}

#[derive(Default)]
enum Escape {
    #[default]
    Text,
    Esc,
    Csi,
    Osc,
    /// an OSC string terminator follows
    OscEsc,
}

impl<W: io::Write> TermFlowWriter<'_, W> {
    pub fn new(term: &mut W, col: u16, width: u16) -> TermFlowWriter<'_, W> {
        TermFlowWriter {
            term, flow: Flow::start(col), width,
            escape: Escape::default(),
            utf8: [0; 4], utf8_len: 0,
        }
    }

    /// resolves the wrap a terminal defers after the last column was filled, so
    /// that a relative move cannot land one row too low
    pub fn break_pending(&mut self) -> io::Result<()> {
        if self.width != 0 && self.flow.col >= self.width {
            self.term.write_all(b"\r")?;
            self.flow.col = 0;
        }

        Ok(())
    }

    fn char(&mut self, c: char) -> io::Result<()> {
        let mut buf = [0; 4];
        let drawn = visible(c).unwrap_or(c);
        let text = drawn.encode_utf8(&mut buf);

        self.flow.advance(cell(drawn), self.width);
        self.term.write_all(text.as_bytes())
    }

    /// a character is counted only once it is complete
    fn utf8_flush(&mut self) -> io::Result<()> {
        let mut buf = [0; 4];
        buf[..self.utf8_len].copy_from_slice(&self.utf8[..self.utf8_len]);

        match std::str::from_utf8(&buf[..self.utf8_len]) {
            Ok(text) => {
                self.utf8_len = 0;

                for c in text.chars() {
                    self.char(c)?;
                }
            },
            Err(err) if err.error_len().is_none() && self.utf8_len < 4 => (),
            Err(_) => {
                self.utf8_len = 0;
                self.char('\u{FFFD}')?;
            }
        }

        Ok(())
    }

    fn byte(&mut self, byte: u8) -> io::Result<()> {
        match self.escape {
            Escape::Text => match byte {
                0x1b => {
                    self.escape = Escape::Esc;
                    self.term.write_all(&[byte])
                },
                b'\n' => {
                    self.flow.new_row();
                    self.term.write_all(b"\r\n")
                },
                b'\r' => {
                    self.flow.col = 0;
                    self.term.write_all(&[byte])
                },
                byte if byte < 0x80 => self.char(byte as char),
                _ => {
                    self.utf8[self.utf8_len] = byte;
                    self.utf8_len += 1;
                    self.utf8_flush()
                }
            },
            Escape::Esc => {
                self.escape = match byte {
                    b'[' => Escape::Csi,
                    b']' => Escape::Osc,
                    _ => Escape::Text,
                };

                self.term.write_all(&[byte])
            },
            Escape::Csi => {
                if (0x40..=0x7e).contains(&byte) {
                    self.escape = Escape::Text;
                }

                self.term.write_all(&[byte])
            },
            Escape::Osc => {
                self.escape = match byte {
                    0x07 => Escape::Text,
                    0x1b => Escape::OscEsc,
                    _ => Escape::Osc,
                };

                self.term.write_all(&[byte])
            },
            Escape::OscEsc => {
                self.escape = Escape::Text;
                self.term.write_all(&[byte])
            },
        }
    }
}

impl<W: io::Write> io::Write for TermFlowWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for &byte in buf {
            self.byte(byte)?;
        }

        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.term.flush()
    }
}

impl<F, W> TermTarget for F
where
    F: Fn() -> W,
    W: io::Write
{
    type Writer = W;

    #[inline(always)]
    fn access(&self) -> Self::Writer {
        (self)()
    }
}

pub fn warn<T: TermTarget>(term: &T, msg: &str, err: &anyhow::Error) -> io::Result<()> {
    let mut term = term.access();
    queue!(
        term,
        style::Print(env!("CARGO_PKG_NAME")),
        style::Print(": "),
        style::Print(msg),
        style::Print(err),
    )?;

    // the top level alone hid the actual failure, e.g. the EPERM behind a
    // plain "spawn failed"; print every cause on its own line
    for cause in err.chain().skip(1) {
        queue!(
            term,
            style::Print("\r\n  caused by: "),
            style::Print(cause),
        )?;
    }

    queue!(term, style::Print("\r\n"))?;
    term.flush()
}

#[test]
fn test_prompt_fit() {
    let styled = "\x1b[31msek\x1b[0m \u{200b}> ";
    assert_eq!(prompt_fit(styled, usize::MAX).0, 6);

    let (cells, clipped) = prompt_fit(styled, 4);
    assert_eq!(cells, 6);
    assert_eq!(clipped, "\x1b[31msek\x1b[0m ");

    let (cells, _) = prompt_fit("\x1b]8;;http://x\x07\u{4e2d}", usize::MAX);
    assert_eq!(cells, 2);

    let (_, clipped) = prompt_fit("\x1b[1m\u{4e2d}\u{6587}", 1);
    assert_eq!(clipped, "\x1b[1m\u{4e2d}");
}

#[test]
fn test_term_flow_writer() {
    fn painted(text: &str, width: u16) -> (Vec<u8>, Flow) {
        let mut buf = Vec::new();
        let flow = {
            let mut writer = TermFlowWriter::new(&mut buf, 0, width);
            writer.write_all(text.as_bytes()).unwrap();
            writer.flow
        };
        (buf, flow)
    }

    fn drawn(text: &str) -> String {
        text.chars()
            .map(|c| match c {
                '\n' => "\r\n".to_owned(),
                c => visible(c).unwrap_or(c).to_string()
            })
            .collect()
    }

    for text in [
        "", "abc", "0123456789", "0123456789a", "012345678\u{4e2d}",
        "a\u{200b}b\u{ad}", "a\u{7}b", "ab\ncd", "\u{4e2d}\u{6587}\u{4e2d}", "\u{4f60}\u{597d}\u{4f60}\u{597d}",
    ] {
        let width = 10;
        let (buf, flow) = painted(text, width);

        let mut expected = Flow::start(0);
        expected.text(text, width);

        assert_eq!(std::str::from_utf8(&buf).unwrap(), drawn(text), "{text:?}");
        assert_eq!(flow, expected, "{text:?}");
    }

    let styled = "\x1b[31mred\x1b[0m";
    let (buf, flow) = painted(styled, 10);
    assert_eq!(buf, styled.as_bytes());
    assert_eq!(flow, Flow { rows: 1, col: 3 });

    let mut buf = Vec::new();
    let bytes = "\u{4e2d}".as_bytes();
    {
        let mut writer = TermFlowWriter::new(&mut buf, 0, 10);
        writer.write_all(&bytes[..1]).unwrap();
        writer.write_all(&bytes[1..]).unwrap();
    }
    assert_eq!(buf, "\u{4e2d}".as_bytes());
}
