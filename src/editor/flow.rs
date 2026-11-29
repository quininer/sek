use unicode_width::UnicodeWidthChar;
use crate::ui::render::visible;

/// Where text ends up once the terminal broke the lines. Counting only, never
/// cutting, and shared by measuring and drawing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flow {
    pub rows: u16,
    pub col: u16,
}

impl Flow {
    pub fn start(col: u16) -> Flow {
        Flow { rows: 1, col }
    }

    pub fn point(&self) -> (u16, u16) {
        (self.rows.saturating_sub(1), self.col)
    }

    pub fn new_row(&mut self) {
        self.rows = self.rows.saturating_add(1);
        self.col = 0;
    }

    pub fn text(&mut self, text: &str, width: u16) {
        for c in text.chars() {
            match c {
                '\n' => self.new_row(),
                '\r' => self.col = 0,
                c => self.advance(cell(c), width)
            }
        }
    }

    pub(crate) fn advance(&mut self, cells: u16, width: u16) {
        if cells == 0 {
            return;
        }

        // a terminal defers the wrap until the next write, which is what makes
        // `col == width` possible, see `TermFlowWriter::break_pending`
        if width != 0 && usize::from(self.col) + usize::from(cells) > usize::from(width) {
            self.new_row();
            self.col = cells;
        } else {
            self.col = self.col.saturating_add(cells);
        }
    }
}

/// `TermFlowWriter` draws exactly what this counts
pub fn cell(c: char) -> u16 {
    visible(c).and_then(|c| c.width()).unwrap_or_default() as u16
}

pub fn flow(text: &str, col: u16, width: u16) -> Flow {
    let mut flow = Flow::start(col);
    flow.text(text, width);
    flow
}

#[test]
fn test_flow() {
    let width = 10;

    assert_eq!(flow("", 0, width), Flow { rows: 1, col: 0 });
    assert_eq!(flow("abc", 4, width), Flow { rows: 1, col: 7 });
    assert_eq!(flow("0123456789a", 0, width), Flow { rows: 2, col: 1 });
    assert_eq!(flow("0123456789", 0, width), Flow { rows: 1, col: 10 });

    assert_eq!(flow("012345678中", 0, width), Flow { rows: 2, col: 2 });
    assert_eq!(flow("a\u{200b}b\u{ad}", 0, width), Flow { rows: 1, col: 2 });
    assert_eq!(flow("a\u{7}b", 0, width), Flow { rows: 1, col: 3 });

    assert_eq!(flow("ab\ncd", 0, width), Flow { rows: 2, col: 2 });
    assert_eq!(flow("ab\n\ncd", 0, width), Flow { rows: 3, col: 2 });
    assert_eq!(flow("0123456789\n01", 0, width), Flow { rows: 2, col: 2 });

    // the break is deferred: only what follows a filled row is on the next one
    assert_eq!(flow("0123456789", 0, width), Flow { rows: 1, col: 10 });
    assert_eq!(flow("0123456789ab", 0, width), Flow { rows: 2, col: 2 });
    assert_eq!(flow("0123", 0, 0), Flow { rows: 1, col: 4 });
}

/// the input area counts parts but draws one stream
#[test]
fn test_flow_counts_the_same_whole_or_in_pieces() {
    let parts = [
        "", "a", "中", "\n", "\n\n", "0123456789", "012345678中", "a\u{200b}b", "a\u{7}b"
    ];

    for width in [1u16, 3, 7, 10] {
        for a in parts {
            for b in parts {
                for c in parts {
                    let mut pieces = Flow::start(0);
                    pieces.text(a, width);
                    pieces.text(b, width);
                    pieces.text(c, width);

                    let mut whole = String::from(a);
                    whole.push_str(b);
                    whole.push_str(c);

                    assert_eq!(pieces, flow(&whole, 0, width), "{a:?}{b:?}{c:?} at {width}");
                }
            }
        }
    }
}
