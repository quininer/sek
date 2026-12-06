use crossterm::{ queue, style, cursor };
use unicode_width::{ UnicodeWidthChar, UnicodeWidthStr };
use crate::{ editor, ui };
use crate::ui::layout::{ self, Layout, Axis, Justify };
use crate::util::RefWriter;
use crate::util::arena::Id;
use crate::shell::Shell;
use crate::editor::flow::Flow;
use crate::ui::render::{ ElementImpl, Fill, LimitAndFill, TermFlowWriter, Visible, visible, visible_width, prompt_fit };

pub struct Editor {
    pub layout: layout::Tree,
    pub table: ui::Table,

    pub insert_line: Id<layout::Node>,
    pub complete_selector: Id<layout::Node>,
    pub path_selector: Id<layout::Node>,
    pub tail: Id<layout::Node>,
}

impl Default for Editor {
    fn default() -> Self {
        use ui::Element;

        const TAG_PATH_SELECTOR: u32 = 1;
        const TAG_COMPLETE_SELECTOR: u32 = 2;
        const TAG_TAIL: u32 = 3;
        const TAG_INSERT_LINE: u32 = 4;
        
        let mut layout = layout::Tree::default();
        let root = layout.root();

        let insert = ui::Box::new((
            ui::Elem::new(PROMPT),
            ui::Elem::new(INSERT_LINE)
                .tag(TAG_INSERT_LINE)
                .style(|style| style
                    .justify(Justify::Stretch)
                    .overflow(true)
                ),
            // anchored at the right edge, hidden once the input reaches it
            ui::Elem::new(RPROMPT)
                .style(|style| style
                    .justify(Justify::End)
                    .overlay(true)
                )
        ));

        let complete_selector = ui::Box::new(
            ui::Elem::new(COMPLETE_SELECTOR)
                .style(|style| style.axis(Axis::Vertical))
        )
            .tag(TAG_COMPLETE_SELECTOR)
            .style(|style| style
                .axis(Axis::Vertical)
                .hidden(true)
            );

        let path_selector = ui::Box::new((
            ui::Box::new(ui::Elem::new(PATH_LINE)
                .style(|style| style
                    .justify(Justify::Stretch)
                    .overflow(true)
                )
            ),
            ui::Box::new((
                ui::Elem::new(PATH_SELECTOR.0)
                    .style(|style| style
                        .axis(Axis::Vertical)
                        .justify(Justify::Stretch)
                    ),
                ui::Elem::new(PATH_SELECTOR.1)
                    .style(|style| style
                        .axis(Axis::Vertical)
                        .justify(Justify::Stretch)
                    ),
                ui::Elem::new(PATH_SELECTOR.2)
                    .style(|style| style
                        .axis(Axis::Vertical)
                        .justify(Justify::Stretch)
                    ),
            ))
                .style(|style| style.justify(Justify::Stretch)),
        ))
            .tag(TAG_PATH_SELECTOR)
            .style(|style| style
                .axis(Axis::Vertical)
                .justify(Justify::Stretch)
                .hidden(true)
            );

        let command = ui::Box::new((
            ui::Elem::new(MODE),
            ui::Elem::new(COMMAND_LINE).style(|style| style.justify(Justify::Stretch)),
            ui::Elem::new(TIPS).style(|style| style.justify(Justify::End)),
        ));

        let tail = ui::Box::new((
            command,
            ui::Box::new(ui::Elem::new(ERROR))
        ))
            .tag(TAG_TAIL)
            // what a selector may expand to is between the input and this, so
            // it takes its rows at the end of the screen and the selector gets
            // the rest; with no selector the rows stay right under the input
            .style(|style| style
                .axis(Axis::Vertical)
                .justify(Justify::End)
            );

        let mut table = ui::Table::default();
        let mut map = Vec::new();

        (insert, complete_selector, path_selector, tail)
            .walk(&mut layout, &mut table, &mut map, root);

        let mut editor = Editor {
            layout, table,
            insert_line: Id::default(),
            complete_selector: Id::default(),
            path_selector: Id::default(),
            tail: Id::default(),
        };

        for (tag, id) in map {
            match tag {
                TAG_INSERT_LINE => editor.insert_line = id,
                TAG_COMPLETE_SELECTOR => editor.complete_selector = id,
                TAG_PATH_SELECTOR => editor.path_selector = id,
                TAG_TAIL => editor.tail = id,
                _ => unreachable!()
            }
        }

        editor
    }
}

const PROMPT: ElementImpl = ElementImpl {
    measure: |shell, _avail| {
        let (cells, _) = prompt_fit(shell.prompt.as_str(), usize::MAX);
        (cells != 0).then_some(layout::Measure::line(cells, None))
    },
    render: |shell, layout, current, mut term| {
        debug_assert_eq!(layout.padding, 0);

        let (_, text) = prompt_fit(shell.prompt.as_str(), layout.size.0.into());
        queue!(term, style::Print(text))?;

        current.x += layout.size.0;
        Ok(())
    }
};

const RPROMPT: ElementImpl = ElementImpl {
    measure: |shell, avail| {
        let right = shell.prompt.right();
        let (cells, _) = prompt_fit(right, usize::MAX);
        (cells != 0).then_some(())?;

        // only the first line of the input shares the row with the prompt
        let buf = shell.editor.insert.as_str();
        let (start, end) = shell.editor.insert.lines().next()?;
        let used = visible_width(&buf[start..end]) + 1 + cells;

        (used <= usize::from(avail.0)).then_some(layout::Measure::line(cells, None))
    },
    render: |shell, layout, current, mut term| {
        if layout.size.0 == 0 {
            return Ok(());
        }

        let (_, text) = prompt_fit(shell.prompt.right(), layout.size.0.into());
        queue!(term, style::Print(text))?;

        current.x += layout.size.0;
        Ok(())
    }
};

const INSERT_LINE: ElementImpl = ElementImpl {
    measure: |shell, avail| {
        let (s0, s1) = shell.editor.insert.split(shell.editor.insert.point());
        // the selector already shows what is being completed
        let suggest = match shell.editor.mode {
            editor::Mode::Path | editor::Mode::Complete => "",
            _ => shell.editor.suggestion.as_str(&shell.editor.insert),
        };

        let mut flow = Flow::start(0);
        flow.text(s0, avail.0);
        let (row, col) = flow.point();
        flow.text(s1, avail.0);
        flow.text(suggest, avail.0);

        let cursor = shell.editor.command.is_empty()
            .then_some(layout::Point { x: col, y: row });

        Some(layout::Measure::flowed(flow.rows, cursor))
    },
    render: |shell, layout, current, mut term| {
        use crate::shell::syntax::highlight::colour;

        let mut term = TermFlowWriter::new(&mut term, 0, layout.size.0);
        
        if let Some(cmd) = shell.ast {
            colour(shell, cmd, shell.editor.insert.as_str(), RefWriter(&mut term))?;
        } else {
            queue!(term,
                style::Print(shell.editor.insert.as_str()),
            )?;
        }

        let suggest = match shell.editor.mode {
            editor::Mode::Path | editor::Mode::Complete => "",
            _ => shell.editor.suggestion.as_str(&shell.editor.insert),
        };
        if !suggest.is_empty() {
            let config = shell.config.borrow();
            let color = config.theme.suggest.color().unwrap_or(style::Color::DarkGrey);
            queue!(term,
                style::SetForegroundColor(color),
                style::Print(suggest),
                style::ResetColor,
            )?;
        }

        term.break_pending()?;

        let (row, col) = term.flow.point();
        // a leaf may draw past the rows it reserved, pushing the frame down
        debug_assert!(row + 1 >= layout.size.1);

        *current = layout::flowed(layout.range.start, layout::Point { x: col, y: row },
            layout.size.0);
        Ok(())
    }
};

const MODE: ElementImpl = ElementImpl {
    measure: |shell, _avail| shell.editor.mode.str()
        .map(|s| layout::Measure::line(s.width() + 1, None)),
    render: |shell, layout, current, mut term| {
        if let Some(s) = shell.editor.mode.str() {
            queue!(term,
                style::SetColors(
                    style::Colors::new(style::Color::Black, style::Color::White)
                ),
                style::Print(" "),
                style::Print(s),
                style::ResetColor,
            )?;
        }

        current.x += layout.size.0;
        Ok(())
    }
};

const COMMAND_LINE: ElementImpl = ElementImpl {
    measure: |shell, _avail| {
        match shell.editor.mode {
            editor::Mode::Normal
            | editor::Mode::Visual
            | editor::Mode::Path => (),
            editor::Mode::Complete if !shell.editor.command.is_empty() => (),
            _ => return None
        }

        let (s0, s1) = shell.editor.command.split(shell.editor.command.point());

        Some(layout::Measure::line(
            s0.width() + s1.width(),
            shell.editor.ready.is_none()
                .then(|| s0.width())
                .filter(|_| !shell.editor.command.is_empty())
        ))
    },
    render: |shell, layout, current, mut term| {
        let hint = match shell.editor.mode {
            editor::Mode::Normal
            | editor::Mode::Visual
            | editor::Mode::Path => true,
            editor::Mode::Complete if !shell.editor.command.is_empty() => true,
            _ => false
        };
        
        if hint {
            let command = shell.editor.command.as_str();
            queue!(term,
                style::SetColors(style::Colors::new(style::Color::Black, style::Color::White)),
                style::Print(LimitAndFill(
                    command.chars().filter_map(visible),
                    Some(' '),
                    layout.size.0.into()
                )),
                style::ResetColor,
            )?
        }

        current.x += layout.size.0;
        Ok(())
    }
};

const TIPS: ElementImpl = ElementImpl {
    measure: |shell, _avail| {
        if let Some(c) = shell.editor.ready {
            return Some(layout::Measure::line(c.width().unwrap_or_default() + 2, None));
        }

        if matches!(shell.editor.mode, editor::Mode::Path)
            && shell.editor.path_selector.current.has_more_below()
        {
            return Some(layout::Measure::line(1, None));
        }

        None
    },
    render: |shell, layout, current, mut term| {
        if let Some(ready) = shell.editor.ready {
            queue!(term,
                style::SetColors(style::Colors::new(style::Color::Black, style::Color::White)),
                style::Print("<"),
                style::Print(ready),
                style::Print(">"),
                style::ResetColor,
            )?;
        } else if matches!(shell.editor.mode, editor::Mode::Path)
            && shell.editor.path_selector.current.has_more_below()
        {
            queue!(term,
                style::SetColors(style::Colors::new(style::Color::Black, style::Color::White)),
                style::Print("…"),
                style::ResetColor,
            )?;
        }

        current.x += layout.size.0;
        Ok(())
    }
};

// a path only ends in a separator when it is a root, which has no parent
fn path_separator(shell: &Shell) -> &'static str {
    if shell.editor.path_selector.path().parent().is_some() {
        "/"
    } else {
        ""
    }
}

const PATH_LINE: ElementImpl = ElementImpl {
    measure: |shell, avail| {
        matches!(shell.editor.mode, editor::Mode::Path)
            .then(|| {
                let path = shell.editor.path_selector.path().to_string_lossy();
                let mut flow = Flow::start(0);
                flow.visible_text(&path, avail.0);
                if let Some(name) = shell.editor.path_selector.selected_name() {
                    let name = name.to_string_lossy();
                    flow.text(path_separator(shell), avail.0);
                    flow.visible_text(&name, avail.0);
                }
                layout::Measure::flowed(flow.rows, None)
            })
    },
    render: |shell, layout, current, mut term| {
        let path = shell.editor.path_selector.path();

        let mut term = TermFlowWriter::new(&mut term, 0, layout.size.0);
        queue!(term, style::Print(Visible(
            path.to_string_lossy().chars()
        )))?;

        if let Some(name) = shell.editor.path_selector.selected_name() {
            let name = name.to_string_lossy();

            queue!(term, style::Print(path_separator(shell)))?;

            let config = shell.config.borrow();
            let color = config.theme.suggest.color().unwrap_or(style::Color::DarkGrey);
            queue!(term,
                style::SetForegroundColor(color),
                style::Print(Visible(name.chars())),
                style::ResetColor,
            )?;
        }

        term.break_pending()?;

        let (row, col) = term.flow.point();
        // a leaf may draw past the rows it reserved, pushing the frame down
        debug_assert!(row + 1 >= layout.size.1);

        *current = layout::flowed(layout.range.start, layout::Point { x: col, y: row },
            layout.size.0);
        Ok(())
    }
};

const PATH_SELECTOR: (ElementImpl, ElementImpl, ElementImpl) = {
    fn measure(shell: &Shell, n: u8) -> Option<layout::Measure> {
        matches!(shell.editor.mode, editor::Mode::Path)
            .then_some(())?;
        let line = match n {
            0 => &shell.editor.path_selector.parent,
            1 => &shell.editor.path_selector.current,
            2 => &shell.editor.path_selector.children,
            _ => unreachable!()
        };

        let rows = line.len().max(line.error().is_some() as usize);
        Some(layout::Measure::rows(rows))
    }

    fn render(
        shell: &Shell,
        layout: &Layout,
        current: &mut layout::Point,
        mut term: RefWriter<'_>,
        n: u8
    )
        -> anyhow::Result<()>
    {
        use crate::editor::path_selector::EntryType;
    
        let list = match n {
            0 => &shell.editor.path_selector.parent,
            1 => &shell.editor.path_selector.current,
            2 => &shell.editor.path_selector.children,
            _ => unreachable!()
        };

        let config = shell.config.borrow();
        let failed = shell.editor.path_selector.failed();
        let mut rows: u16 = 0;

        let mut iter = list.take(layout.size.1.into()).peekable();

        while let Some((hint, entry)) = iter.next() {
            let entry_name = entry.name();
            let name = entry_name.to_string_lossy();
            rows += 1;

            let color = if failed.is_some_and(|failed| failed == entry.path()) {
                config.theme.error.color()
            } else if shell.editor.path_selector.is_selected(entry) {
                Some(style::Color::Yellow)
            } else if entry.is_symlink() {
                Some(style::Color::Cyan)
            } else {
                match entry.type_() {
                    EntryType::Dir => config.theme.variable.color(),
                    EntryType::File => Some(style::Color::White),
                    EntryType::Other => config.theme.single_str.color()
                }
            };

            let color = if hint {
                style::Colors::new(
                    style::Color::Black,
                    color.unwrap_or(style::Color::White)
                )
            } else {
                style::Colors::new(
                    color.unwrap_or(style::Color::White),
                    style::Color::Reset,
                )
            };

            queue!(term,
                cursor::MoveToColumn(layout.range.start.x),
                style::SetColors(color),
                style::Print(LimitAndFill(
                    name.chars().filter_map(visible),
                    Some(' '),
                    layout.size.0.saturating_sub(1).into()
                )),
                style::ResetColor,
            )?;

            if iter.peek().is_some() {
                queue!(term, style::Print('\n'))?;
            }
        }

        if rows == 0
            && let Some((_, err)) = list.error().filter(|_| layout.size.1 != 0)
        {
            let color = style::Colors::new(
                config.theme.error.color().unwrap_or(style::Color::Red),
                style::Color::Reset
            );

            queue!(term,
                style::SetColors(color),
                style::Print(LimitAndFill(
                    err.chars(),
                    Some(' '),
                    layout.size.0.saturating_sub(1).into()
                )),
                style::ResetColor,
            )?;

            rows = 1;
        }

        queue!(term, cursor::MoveToColumn(layout.range.end.x))?;

        current.x = layout.range.end.x;
        current.y += rows.saturating_sub(1);
        Ok(())      
    }

    const fn imp<const N: u8>() -> ElementImpl {
        ElementImpl {
            measure: |shell, _avail| measure(shell, N),
            render: |shell, layout, current, term|
                render(shell, layout, current, term, N)
        }
    }

    (imp::<0>(), imp::<1>(), imp::<2>())
};

const COMPLETE_SELECTOR: ElementImpl = ElementImpl {
    measure: |shell, avail| {
        matches!(shell.editor.mode, editor::Mode::Complete)
            .then_some(())?;

        Some(layout::Measure::rows(
            std::cmp::min(shell.editor.complete_selector.window.len(), avail.1 as usize)
        ))
    },
    render: |shell, layout, current, mut term| {
        let selector = &shell.editor.complete_selector;

        #[allow(clippy::obfuscated_if_else)]
        let width = (selector.column == 1)
            .then_some(layout.size.0 as usize)
            .unwrap_or(selector.width);

        for (row, chunk) in selector.list
            .chunks(selector.column)
            .enumerate()
            .skip(selector.window.start)
            .take(selector.window.len())
        {   
            for (column, comp) in chunk.iter().enumerate() {
                let idx = (row * selector.column) + column;
                let hint = selector.cur == idx;
                let desc = selector.desc.get(idx).map(String::as_str).unwrap_or_default();
                let comp_width = visible_width(comp);
                let desc_width = visible_width(desc);

                let color = if hint {
                    style::Colors::new(style::Color::Black, style::Color::White)
                } else {
                    style::Colors::new(style::Color::White, style::Color::Reset)
                };

                // 'comp (desc)'
                #[allow(clippy::obfuscated_if_else)]
                let prepad = (desc_width != 0).then_some(3).unwrap_or_default();
                let (comp_limit, rem) = if width >= comp_width + prepad {
                    // 'comp '
                    (comp_width, width - comp_width)
                } else {
                    // 'com… '
                    (width - 2, 0)
                };
                let (pad, desc_limit) = rem.checked_sub(prepad + desc_width)
                    // 'comp(pad-1)[ ]'
                    // 'comp(pad)[()]desc[ ]'
                    .map(|pad| (pad - (desc_width == 0) as usize, desc_width))
                    // 'comp (desc…)'
                    .unwrap_or_else(|| (1, rem.saturating_sub(prepad + 1)));

                queue!(term, style::SetColors(color))?;

                if comp_limit == comp_width {
                    queue!(term,
                        style::Print(LimitAndFill(comp.chars().filter_map(visible), None, comp_limit)),
                        style::Print(Fill(' ', pad)),
                    )?;
                } else {
                    queue!(term,
                        style::Print(LimitAndFill(comp.chars().filter_map(visible), None, comp_limit)),
                        style::Print("…"),
                    )?;
                }

                if desc_width != 0 {
                    if desc_limit == desc_width {
                        queue!(term,
                            style::Print('('),
                            style::Print(LimitAndFill(desc.chars().filter_map(visible), None, desc_limit)),
                            style::Print(')'),
                        )?
                    } else {
                        queue!(term,
                            style::Print('('),
                            style::Print(LimitAndFill(desc.chars().filter_map(visible), None, desc_limit)),
                            style::Print('…'),
                            style::Print(')'),
                        )?;
                    }
                }

                queue!(term, style::ResetColor)?;

                if column + 1 != chunk.len() {
                    queue!(term, style::Print(' '))?;
                }
            }

            queue!(term, style::Print("\r\n"))?;
        }

        debug_assert_eq!(
            current.y + selector.window.len() as u16,
            layout.range.end.y
        );

        *current = layout.range.end;
        
        Ok(())        
    }
};

const ERROR: ElementImpl = ElementImpl {
    measure: |shell, _avail| {
        let err = shell.error.as_ref()?;
        let err = err.lines().next().unwrap_or_default();
        Some(layout::Measure::line(err.width(), None))
    },
    render: |shell, layout, current, mut term| {
        let err = shell.error.as_deref().unwrap_or_default();
        let err = err.lines().next().unwrap_or_default();

        queue!(term, style::Print(err))?;

        debug_assert_eq!(
            current.x + err.width() as u16,
            layout.range.end.x
        );

        *current = layout.range.end;

        Ok(())
    }
};
